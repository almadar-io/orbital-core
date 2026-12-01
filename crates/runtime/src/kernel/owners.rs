//! Who owns each trait's state, and which `listens` edges cross owners (P-057 Phase 4, the owners fact). An owner is
//! the unit Erlang calls a process: a viewer's session, the program's one shared instance (a `boot` trait or a store
//! driver), or a keyed row (EXEC-STEP-1a). A delivery along an edge that crosses owners is a message from one owner to
//! another; one that stays inside an owner is that owner's own work. Both kernels read this fact from
//! `program/inputs { owners: true }` and never derive it again.

use super::*;
use super::scheduler::{Runnable, TurnEnd};
pub(crate) use super::completion_route::{RouteEnd, RouteRun};
use std::collections::BTreeMap;

/// The class of owner a trait's state belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerClass {
    /// One instance per viewer's session.
    Session,
    /// One program-wide instance: a `boot` trait, or a trait of a store driver's orbital.
    Shared,
    /// One owner per row: deliveries reach it by a `per` key.
    Row,
}

impl OwnerClass {
    pub fn as_str(self) -> &'static str {
        match self {
            OwnerClass::Session => "session",
            OwnerClass::Shared => "shared",
            OwnerClass::Row => "row",
        }
    }
}

impl RuntimeKernel {
    /// The owner class of `trait_name`'s state. A keyed trait is a row owner wherever it is mounted.
    pub fn owner_class(&self, trait_name: &str) -> OwnerClass {
        if self.listener_manager.is_keyed(trait_name) {
            OwnerClass::Row
        } else if self.program_wide(trait_name) || self.orbital_of_trait(trait_name).is_some_and(|orbital| self.io.is_store_driver(&orbital)) {
            OwnerClass::Shared
        } else {
            OwnerClass::Session
        }
    }

    /// `{ traits: [{ trait, owner }], edges: [{ event, from?, to, triggers, keyed, crossing }] }`, each list in name
    /// order. An edge crosses owners when it is keyed (its target is a row, an owner of its own), when its target's
    /// owner class differs from its source's, or when it names no source trait and its target is not a session
    /// trait (any emitter may reach that shared owner).
    pub fn owners_fact(&self) -> Value {
        let mut names: Vec<String> = self.registry.trait_definitions.read().keys().cloned().collect();
        names.sort();
        let traits: Vec<Value> = names
            .iter()
            .map(|name| {
                Value::object(ValueMap::from_iter([
                    ("trait".into(), Value::string(name.clone())),
                    ("owner".into(), Value::string(self.owner_class(name).as_str())),
                ]))
            })
            .collect();
        let mut edges: Vec<(String, String, String, String, bool, bool)> = Vec::new();
        for (target, listeners) in self.listener_manager.all_listeners() {
            let to = self.owner_class(&target);
            for listener in listeners {
                let from_trait = match &listener.source {
                    Some(orbital_core_base::schema::types::ListenSource::Trait { trait_name, .. })
                    | Some(orbital_core_base::schema::types::ListenSource::Orbital { trait_name, .. }) => Some(trait_name.clone()),
                    _ => None,
                };
                let keyed = listener.key.is_some();
                let crossing = keyed
                    || match &from_trait {
                        Some(source) => self.owner_class(source) != to,
                        None => to != OwnerClass::Session,
                    };
                edges.push((listener.event_pattern.clone(), from_trait.unwrap_or_default(), target.clone(), listener.triggers.clone(), keyed, crossing));
            }
        }
        edges.sort();
        let edges: Vec<Value> = edges
            .into_iter()
            .map(|(event, from, to, triggers, keyed, crossing)| {
                let mut edge = ValueMap::default();
                edge.insert("event".into(), Value::string(event));
                if !from.is_empty() {
                    edge.insert("from".into(), Value::string(from));
                }
                edge.insert("to".into(), Value::string(to));
                edge.insert("triggers".into(), Value::string(triggers));
                edge.insert("keyed".into(), Value::Bool(keyed));
                edge.insert("crossing".into(), Value::Bool(crossing));
                Value::object(edge)
            })
            .collect();
        Value::object(ValueMap::from_iter([("traits".into(), Value::array(traits)), ("edges".into(), Value::array(edges))]))
    }

    /// Each outcome's `(owner class, crossing)` in one dispatch's outcomes (EXEC-CONC-10), as both kernels report them:
    /// a session's traits are one owner, a row of a keyed trait is its own, any other trait is its own; a step crosses
    /// when its owner is not the one the dispatch's first step ran on.
    pub fn outcome_owners(&self, outcomes: &[(String, crate::process_result::ProcessEventResult)]) -> Vec<(&'static str, bool)> {
        let owner = |trait_name: &str, result: &crate::process_result::ProcessEventResult| {
            let class = self.owner_class(trait_name);
            let row = crate::process_result::public_entity_id(&result.entity_id);
            let id = match class {
                OwnerClass::Session => "session".to_string(),
                OwnerClass::Row if !row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON => format!("{trait_name}#{row}"),
                _ => trait_name.to_string(),
            };
            (class.as_str(), id)
        };
        let first = outcomes.first().map(|(trait_name, result)| owner(trait_name, result).1);
        outcomes
            .iter()
            .map(|(trait_name, result)| {
                let (class, id) = owner(trait_name, result);
                (class, first.as_ref().is_some_and(|first| *first != id))
            })
            .collect()
    }
}

/// What one owner sends another (EXEC-CONC-10): deliveries along crossing edges, in the order the sender made them,
/// or a tick's firing on rows the receiver owns, in the session that armed them (`None` for the program session).
pub(crate) enum OwnerMessage {
    /// Deliveries, with the `(trait, row)` the sender resolved the first one's key to (P-058 L6): the instance a hold
    /// postpones them for.
    Deliver(VecDeque<CascadeItem>, Option<Box<(String, String)>>),
    Tick { trait_name: String, tick: String, session: Option<Arc<str>>, rows: Vec<(String, String)> },
    /// A host's answer to a keyed ask one of this owner's rows made, run by the sink that booked the ask.
    Completion(OwnerCompletion),
    /// One unit of a viewer's dispatch on state this owner runs: stepped here and replied to its caller, who waits.
    Call(Box<super::dispatch_run::CalledUnit>, OwnerCall),
    /// A tick timer's pass, the program's own work (P-058 P5-2): run as the timer's thread ran it, at most one queued or
    /// running per kernel.
    TickPass(TickPassFn, TickPassTicket),
    /// One tick a tick pass found due (P-058 L4): fired over its trait's rows in the program session, as the pass fired
    /// it, as a message of its own.
    DueTick { trait_name: String, tick: String },
    /// The rest of a cascade this owner's turn yielded (P5-1b): at the front of its mailbox, never refused by the bound.
    Continue(Box<YieldedTurn>),
    /// The end of a session this scheduler runs (EXEC-DIST-9): run in the owner's turn, never refused by the bound.
    /// `ended` is told once it has run, for a host's thread that waits on it (P-058 L8).
    EndSession { session: String, ended: Option<std::sync::mpsc::SyncSender<()>> },
    /// A viewer's dispatch begun off the scheduler threads (P-058 P5-3), run as its session's message; its caller waits.
    Dispatch(Box<super::viewer_dispatch::ViewerMessage>),
}

pub use super::scheduler::UNITS_PER_TURN;

/// The rest of a cascade whose scheduler turn spent its budget at a unit boundary (P5-1b): it runs as its owner's next
/// turn, ahead of the owner's other mail, so the dispatch stays one dispatch. Dropped unrun (its owner's mailbox or
/// kernel went, its session ended, a panic), what the runner holds for it ends the dispatch with an error to whoever
/// waits.
pub struct YieldedTurn {
    pub(crate) continuation: crate::resumable::DispatchContinuation,
    /// What the runner keeps for the rest of the dispatch: its scope (so its keyed asks' completions stay postponed) and
    /// what its end reports.
    pub(crate) held: Box<dyn std::any::Any + Send>,
    /// `<trait>:<event>` of the message that began the cascade, or `store-pass:<key>`: its schedule point's tail.
    pub(crate) what: String,
    /// The cascade is a viewer's dispatch sent to its session's owner (P5-3): its turns run as its first did.
    pub(crate) viewer: bool,
    /// The cascade is a host's answer's route (P-058 L3): it runs whole, as the answer did before it could park, whatever
    /// becomes of its session meanwhile; that session's end waits for it.
    pub(crate) completion: bool,
    /// The session's turn its dispatch keeps while it is parked on a store call without its lane (P5-4, owner
    /// 2026-11-30, Q1): given back once the dispatch holds its lane again.
    pub(crate) session_turn: Option<SessionCallTurn>,
    /// Its dispatch was dropped while it was parked (its session ended): what is left only ends the frames of the store
    /// calls it had open, once each has its reply, as the dispatch would have.
    pub(crate) abandoned: bool,
    /// Set when the reply its dispatch was parked on landed: the turn is a resume.
    pub(crate) resume: Option<Resume>,
    /// When it was parked on its call, by the kernel's monotonic clock; 0 when it never was.
    pub(crate) parked_ns: u64,
}

/// When a parked dispatch's reply landed, read when its resume begins.
pub(crate) struct Resume {
    landed_ns: u64,
    held_by_lane: std::sync::atomic::AtomicBool,
}

/// A pool's park and resume running totals (P-058 park cost); atomics only.
#[derive(Default)]
struct ParkCounts {
    resumes: std::sync::atomic::AtomicU64,
    resume_wait_us: std::sync::atomic::AtomicU64,
    resume_wait_max_us: std::sync::atomic::AtomicU64,
    on_store_calls: std::sync::atomic::AtomicU64,
    on_owner_calls: std::sync::atomic::AtomicU64,
    viewer_dispatches: std::sync::atomic::AtomicU64,
    held_by_lane: std::sync::atomic::AtomicU64,
    /// Resumes that found the call they were parked on still unanswered.
    not_ready: std::sync::atomic::AtomicU64,
    run_in_turn: std::sync::atomic::AtomicU64,
    /// Resumes a landed reply handed to the run-next slot of the scheduler thread that landed it.
    run_next: std::sync::atomic::AtomicU64,
    session_turn_wakes: std::sync::atomic::AtomicU64,
    /// A store frame's driver pass, from being sent to starting.
    frame_pass_queue: super::scheduler::Timing,
    /// Each turn of a store frame's driver pass, its first and the rest it yielded.
    frame_pass_run: super::scheduler::Timing,
}

impl ParkCounts {
    fn note(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn resumed(&self, resume: &Resume) {
        let waited_us = super::lane::clock_ns().saturating_sub(resume.landed_ns) / 1_000;
        Self::note(&self.resumes);
        self.resume_wait_us.fetch_add(waited_us, std::sync::atomic::Ordering::Relaxed);
        self.resume_wait_max_us.fetch_max(waited_us, std::sync::atomic::Ordering::Relaxed);
    }

    fn held_by_lane(&self, resume: &Resume) {
        if !resume.held_by_lane.swap(true, std::sync::atomic::Ordering::Relaxed) {
            Self::note(&self.held_by_lane);
        }
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let count = |counter: &std::sync::atomic::AtomicU64| usize::try_from(counter.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        let mut rows = vec![
            ("parkResumes", count(&self.resumes)),
            ("parkResumeWaitUs", count(&self.resume_wait_us)),
            ("parkResumeWaitMaxUs", count(&self.resume_wait_max_us)),
            ("parksOnStoreCalls", count(&self.on_store_calls)),
            ("parksOnOwnerCalls", count(&self.on_owner_calls)),
            ("viewerDispatchesRun", count(&self.viewer_dispatches)),
            ("resumesHeldByLane", count(&self.held_by_lane)),
            ("parkResumesNotReady", count(&self.not_ready)),
            ("resumesRunInTurn", count(&self.run_in_turn)),
            ("resumesRunNext", count(&self.run_next)),
            ("sessionTurnWakes", count(&self.session_turn_wakes)),
        ];
        rows.extend(self.frame_pass_queue.rows(["framePassQueueUs", "framePassQueueCount", "framePassQueueMaxUs"]));
        rows.extend(self.frame_pass_run.rows(["framePassRunUs", "framePassRunCount", "framePassRunMaxUs"]));
        rows
    }
}

impl YieldedTurn {
    /// Whether this is the rest of a parked dispatch whose reply has landed.
    fn resumes(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Continue(turn) if turn.resume.is_some())
    }
    /// Whether the session the cascade runs for has ended: the rest of it is dropped, as a message to an ended owner is.
    fn session_ended(&self, kernel: &RuntimeKernel) -> bool {
        self.continuation.run.session().is_some_and(|session| kernel.session_ended(session))
    }

    /// A dispatch parked on a call takes its kernel's lane again, then gives back the session turn it kept meanwhile, so
    /// no other dispatch of the session steps between its call and its rest.
    fn take_lane_again(&mut self, kernel: &RuntimeKernel) -> Result<(), KernelError> {
        let Some(session_turn) = self.session_turn.take() else { return Ok(()) };
        let owner = self.continuation.owner.clone();
        let taken = owner.as_deref().unwrap_or(kernel).take_parked_lane(&mut self.continuation);
        drop(session_turn);
        taken
    }
}

/// The store call a driver's pass answers, carried through the runner that drives the pass.
pub struct PassCall(pub(crate) super::store_park::StoreCall);

/// A called unit's caller, answered once the unit's run ends with what the unit did (P-058 L2); dropped unanswered, the
/// call answers that its owner ended.
pub struct CalledAnswer {
    pub(crate) call: OwnerCall,
    pub(crate) replied: Arc<orbital_core_base::sync::Mutex<Option<super::dispatch_run::CalledReply>>>,
}

impl CalledAnswer {
    /// The called unit's run ended with `driven`.
    pub(crate) fn finish(self, driven: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {
        let answer = match driven {
            Err(crate::resumable::DispatchError::Kernel(error)) => Err(error),
            Err(crate::resumable::DispatchError::Resume(error)) => Err(KernelError::Internal(error.to_string())),
            Ok(_) => self.replied.lock().take().ok_or_else(|| KernelError::Internal("the called unit ended without a reply".to_string())),
        };
        self.call.answer(answer);
    }

    /// `<trait>:<event>` of the unit called.
    pub(crate) fn what(&self) -> &str {
        self.call.callee.slot().what()
    }
}

/// What a host's tick timer runs once per firing: its whole tick pass.
pub type TickPassFn = Arc<dyn Fn() + Send + Sync>;

/// What became of a tick timer's firing ([`RuntimeKernel::send_tick_pass`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickPassSent {
    /// Sent to the program's mailbox; a scheduler thread runs it.
    Sent,
    /// A pass is still queued or running: this firing is not queued again.
    Coalesced,
    /// No owners are served: it ran on the calling thread.
    RanHere,
}

/// Held by a queued or running tick pass; dropped (run, refused or dropped unrun) it lets the next firing be sent.
pub(crate) struct TickPassTicket(std::sync::Weak<OwnerPool>);

impl Drop for TickPassTicket {
    fn drop(&mut self) {
        if let Some(pool) = self.0.upgrade() {
            pool.tick_pending.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

/// What became of a due tick a tick pass sent ([`RuntimeKernel::send_due_tick`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueTickSent {
    /// Sent to the program's mailbox as a message of its own.
    Sent,
    /// Its last firing is still queued or running: this one is not sent.
    Coalesced,
    /// The program's mailbox is full: this firing is dropped and counted.
    Refused,
    /// No owners are served: the host fires it where it is.
    Unserved,
}

/// The due ticks sent to the program's mailbox (P-058 L4), each from its send until its dispatch ends, and the firings
/// not sent.
#[derive(Default)]
struct DueTicks {
    book: orbital_core_base::sync::Mutex<DueTickBook>,
    coalesced: std::sync::atomic::AtomicU64,
    refused: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct DueTickBook {
    /// Each `(trait, tick)` queued or running.
    open: std::collections::HashSet<(String, String)>,
    /// The tick whose dispatch a yielded or parked rest goes on, by that dispatch's id.
    rests: std::collections::HashMap<u64, (String, String)>,
}

impl DueTicks {
    /// The tick `message`, about to run from `to`'s mailbox, fires or goes on.
    fn of(&self, to: Option<usize>, message: &OwnerMessage) -> Option<(String, String)> {
        match (to, message) {
            (None, OwnerMessage::DueTick { trait_name, tick }) => Some((trait_name.clone(), tick.clone())),
            (None, OwnerMessage::Continue(turn)) => self.book.lock().rests.get(&turn.continuation.dispatch_id()).cloned(),
            _ => None,
        }
    }

    /// `tick`'s message ended: its dispatch goes on as the rest `rest` names, or it ended and the tick may be sent again.
    fn ended(&self, tick: Option<(String, String)>, rest: Option<u64>) {
        let Some(tick) = tick else { return };
        let mut book = self.book.lock();
        book.rests.retain(|_, held| *held != tick);
        match rest {
            Some(id) => {
                book.rests.insert(id, tick);
            }
            None => {
                book.open.remove(&tick);
            }
        }
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let count = |counter: &std::sync::atomic::AtomicU64| usize::try_from(counter.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        vec![("dueTicksOpen", self.book.lock().open.len()), ("dueTicksCoalesced", count(&self.coalesced)), ("dueTicksRefused", count(&self.refused))]
    }
}

thread_local! {
    /// The dispatch whose rest the runner sent on from the mailbox message this thread runs (P-058 L4).
    static DUE_REST: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The mailbox message this thread runs leaves `turn` as the rest of its dispatch.
fn note_rest(turn: &YieldedTurn) {
    DUE_REST.with(|held| held.set(Some(turn.continuation.dispatch_id())));
}

/// The most messages one owner's or one store frame's mailbox holds waiting (owner 2026-11-30 night: a bound with a
/// refusal, never unbounded growth). A box ramp's busiest lane took 33,622 turns over six ramps; a mailbox this deep is
/// minutes of backlog at the measured turn cost and tens of megabytes held, a program that is no longer keeping up.
pub(crate) const MAILBOX_BOUND: usize = 65_536;

/// The viewer a host's program dispatches are booked under ([`RuntimeKernel::send_program_dispatch`]): no session is
/// named by an empty id, so they wait only on each other.
const PROGRAM_DISPATCHES: &str = "";

/// The parks a pool keeps named for its report: enough for one dispatch's chain of calls.
const PARK_LOG: usize = 64;

/// Run one mailbox message (owner 2026-11-30 night, R3) or one dispatch in place (owner 2026-12-01), a panic in it caught
/// and answered with its cause.
#[allow(clippy::let_and_return)]
pub(crate) fn contained<R>(work: impl FnOnce() -> R) -> Result<R, String> {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|cause| {
        cause
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| cause.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic with no message".to_string())
    });
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    let ran = Ok(work());
    ran
}

/// The failure a call's caller gets when its message is refused by a full mailbox.
fn refused_text() -> String {
    format!("the owner's mailbox is full ({MAILBOX_BOUND} messages waiting): the call was refused")
}

fn refused_call() -> KernelError {
    KernelError::Internal(refused_text())
}

impl OwnerMessage {
    /// The schedule point that records this message's start on its owner (P-058 recorded schedule).
    fn point(&self) -> String {
        match self {
            OwnerMessage::Deliver(items, _) => {
                let (trait_name, event) = items.front().map(|item| (item.trait_name.as_str(), item.event.as_str())).unwrap_or_default();
                format!("message:deliver:{trait_name}:{event}")
            }
            OwnerMessage::Tick { trait_name, tick, .. } => format!("message:tick:{trait_name}:{tick}"),
            OwnerMessage::Completion(completion) => format!("message:completion:{}:{}", completion.kind.as_str(), completion.key),
            OwnerMessage::Call(unit, _) => format!("message:call:{}:{}", unit.trait_name(), unit.event()),
            OwnerMessage::TickPass(..) => "message:tick-pass".to_string(),
            OwnerMessage::DueTick { trait_name, tick } => format!("message:due-tick:{trait_name}:{tick}"),
            OwnerMessage::Continue(turn) => format!("message:continue:{}", turn.what),
            OwnerMessage::EndSession { session, .. } => format!("message:end-session:{session}"),
            OwnerMessage::Dispatch(_) => "message:dispatch".to_string(),
        }
    }
}

/// How a host answered a keyed ask.
pub enum CompletionKind {
    Complete(Result<Value, OsError>),
    Settle(Result<Value, Value>),
    Ended,
}

impl CompletionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            CompletionKind::Complete(_) => "complete",
            CompletionKind::Settle(_) => "settle",
            CompletionKind::Ended => "ended",
        }
    }
}

/// A host's answer to the keyed ask `key` made at `site`, as an owner's or a store frame's mailbox holds it.
pub struct OwnerCompletion {
    pub site: CallSite,
    pub key: String,
    pub kind: CompletionKind,
    /// What the sender holds until the completion has run or is dropped unrun.
    pub receipt: Option<Receipt>,
}

/// A value held by a mailed completion and dropped with it.
pub struct Receipt(#[allow(dead_code)] Box<dyn Send>);

impl Receipt {
    pub fn new(held: impl Send + 'static) -> Self {
        Receipt(Box::new(held))
    }
}

/// Where a delivery steps (`RuntimeKernel::unit_owner_in`).
pub(super) enum UnitOwner {
    Send(Arc<OwnerPool>, Option<usize>),
    Here(Option<super::lane::LaneGuard>),
    /// A viewer's unit on state another owner runs (a row kernel's row, `Some`, or the program's, `None`): called
    /// there, this kernel's lane held until it replies.
    Call(Arc<OwnerPool>, Option<usize>),
}

/// The edge a dispatch nested in place would have had to call another owner for (owner 2026-11-30 night, Q2): it holds
/// its outer dispatch's turn, so it may neither call nor step the other owner's state; the dispatch fails naming it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedCrossing {
    pub trait_name: String,
    pub row: Option<String>,
    /// The owner it would have reached: `program` or `scheduler-<n>`.
    pub to: String,
    /// The session kernel the nested dispatch runs on: `scheduler-<n>`.
    pub from: String,
}

impl std::fmt::Display for NestedCrossing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a dispatch nested in place on {} cannot reach trait {} row {} owned by {}: a nested dispatch holds its outer dispatch's turn and may not call another owner (EXEC-CONC-10)",
            self.from,
            self.trait_name,
            self.row.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON),
            self.to
        )
    }
}

fn owner_label(owner: Option<usize>) -> String {
    owner.map_or_else(|| "program".to_string(), |index| format!("scheduler-{index}"))
}

/// What the host holds for the dispatch a scope of its serves, opaque to the kernel: a run started on a thread where
/// one is open carries it, and a unit that run calls another owner for is answered in it.
pub type HostHandle = Arc<dyn std::any::Any + Send + Sync>;

/// The host scopes open on each thread, innermost last.
#[derive(Default)]
pub(crate) struct HostScopes {
    open: orbital_core_base::sync::Mutex<std::collections::HashMap<orbital_core_base::sync::ThreadKey, Vec<(u64, HostHandle)>>>,
    next: std::sync::atomic::AtomicU64,
}

/// One host scope open on a thread; dropping it, on any thread, closes it.
pub struct HostScopeTicket {
    scopes: Arc<HostScopes>,
    thread: orbital_core_base::sync::ThreadKey,
    id: u64,
}

impl Drop for HostScopeTicket {
    fn drop(&mut self) {
        let mut open = self.scopes.open.lock();
        if let Some(stack) = open.get_mut(&self.thread) {
            stack.retain(|(id, _)| *id != self.id);
            if stack.is_empty() {
                open.remove(&self.thread);
            }
        }
    }
}

/// What a called unit's run ended with: what the unit did, or why its run failed.
pub(crate) type Called = Result<super::dispatch_run::CalledReply, KernelError>;

/// Where a called unit's reply lands (P5-4).
pub(crate) type CalledSlot = super::call::CallSlot<Called>;

/// One reply a parked child of EXEC-CONC-1a waits on (P-058 L7): its store call's or its call to another owner's.
pub(crate) enum ChildWait {
    Store(super::store_park::StoreCall),
    Owner(Arc<CalledSlot>),
}

/// The calls sent counted as open until their callee's end answers or drops.
struct OpenCount(std::sync::Weak<OwnerPool>);

impl Drop for OpenCount {
    fn drop(&mut self) {
        if let Some(pool) = self.0.upgrade() {
            let mut calls = pool.calls.lock();
            calls.open = calls.open.saturating_sub(1);
        }
    }
}

/// The callee's end of a call: answered once; dropped unanswered (its owner ended, its mailbox went), it answers that.
pub(crate) struct OwnerCall {
    _open: OpenCount,
    callee: super::call::Callee<Called>,
}

impl OwnerCall {
    fn new(slot: Arc<CalledSlot>, pool: &Arc<OwnerPool>) -> Self {
        let callee = super::call::Callee::new(
            slot,
            "the owner ended before it stepped the unit it was called for",
            "crashed: the owner's step of the unit it was called for panicked; the message was dropped",
        );
        OwnerCall { _open: OpenCount(Arc::downgrade(pool)), callee }
    }

    pub(crate) fn answer(self, reply: Called) {
        let OwnerCall { _open, callee } = self;
        drop(_open);
        callee.answer(Ok(reply));
    }

    /// End the call for `down`: the unit was not stepped.
    fn end(self, down: super::call::Down) {
        let OwnerCall { _open, callee } = self;
        drop(_open);
        callee.answer(Err(down));
    }
}

/// The caller's end of a call it sent: waited on in place, or kept in the caller's worklist while its dispatch is parked
/// (P5-4). Counted as a caller waiting until it is waited out or dropped.
pub(crate) struct PendingCall {
    slot: Arc<CalledSlot>,
    pool: std::sync::Weak<OwnerPool>,
}

impl PendingCall {
    pub(crate) fn slot(&self) -> &Arc<CalledSlot> {
        &self.slot
    }

    /// The reply, waited for in place when it has not landed yet.
    pub(crate) fn wait(self) -> Called {
        match self.slot.wait() {
            Ok(called) => called,
            Err(down) => Err(KernelError::Internal(down.to_string())),
        }
    }
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut calls = pool.calls.lock();
            calls.waiting = calls.waiting.saturating_sub(1);
        }
    }
}

/// The calls sent and not yet answered, and the callers waiting on one.
#[derive(Default)]
struct CallCounts {
    open: usize,
    waiting: usize,
}

/// Runs a message's dispatch to its end with the host's answers: the host's completion sink, which already keeps the
/// book of keyed asks a dispatch defers and reports what a dispatch it ran did.
pub trait OwnerRunner: Send + Sync {
    fn run_owned(&self, kernel: &RuntimeKernel, first: (&str, &str, &str), progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>);
    /// Run a host's answer taken from a mailbox. `postponed` says the mailbox held it until [`Self::completion_waits`]
    /// answered false; a store frame's completion is run with `false`.
    fn run_completion(&self, kernel: &RuntimeKernel, completion: OwnerCompletion, postponed: bool);
    /// Whether the dispatch that asked `key` is still open: its completion is postponed in the owner's mailbox until it
    /// ends (EXEC-CONC-1).
    fn completion_waits(&self, key: &str) -> bool;
    /// Drive a store driver's pass to its end on its frame's worker, answering its asks as the driver's own work.
    fn run_store_pass(&self, kernel: &RuntimeKernel, progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>;
    /// Drive the one unit another owner called this kernel for to its end, its asks answered in the scope `caller` the
    /// caller's host opened for the caller's dispatch, or as the program's own work when the caller has none.
    fn run_called(&self, kernel: &RuntimeKernel, progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, caller: Option<&HostHandle>) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>;
    /// Drive the unit another owner called this kernel for on this kernel's turns and answer `called` when it ends (P-058
    /// L2): a runner that bounds turns may park it on a store call. By default it runs to its end.
    fn drive_called(&self, kernel: &RuntimeKernel, progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, caller: Option<&HostHandle>, called: CalledAnswer) {
        called.finish(self.run_called(kernel, progress, caller));
    }
    /// Drive a store driver's pass on its frame's turn and end it (P5-1b): a runner that bounds turns may yield it to the
    /// frame's next turn instead. By default it runs to its end.
    fn drive_store_pass(&self, kernel: &RuntimeKernel, progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, call: PassCall) {
        kernel.finish_driver_pass(&call.0, self.run_store_pass(kernel, progress));
    }
    /// Run the next turn of a cascade a turn of this runner yielded. A runner that never yields gets none; one it gets
    /// anyway is dropped, which ends its dispatch.
    fn continue_turn(&self, _kernel: &RuntimeKernel, turn: YieldedTurn) {
        drop(turn);
    }
    /// Run a viewer's dispatch sent to its session's owner (P5-3) as `thread`, its result to `reply`. A runner that drives
    /// none drops it, which answers its caller with an error.
    fn run_viewer_dispatch(&self, _kernel: &RuntimeKernel, dispatch: super::viewer_dispatch::ViewerDispatch, _thread: super::viewer_dispatch::ViewerThread, reply: super::viewer_dispatch::ViewerReplyTo) {
        drop(dispatch);
        drop(reply);
    }
}

thread_local! {
    static DETACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static IN_PLACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FRAME_WORK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static ROUTE_SITE: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}

/// This thread drives a host's answer's route on its site instance `(trait, row)` until the guard drops: a park of the
/// route holds that instance, as a parked called unit holds its own (P-058 L3, coordinator ruling 2026-12-01).
pub(crate) struct RouteSite(Option<(String, String)>);

impl RouteSite {
    pub(crate) fn enter(trait_name: &str, row: &str) -> Self {
        RouteSite(ROUTE_SITE.with(|m| m.replace(Some((trait_name.to_string(), row.to_string())))))
    }

    fn current() -> Option<(String, String)> {
        ROUTE_SITE.with(|m| m.borrow().clone())
    }
}

impl Drop for RouteSite {
    fn drop(&mut self) {
        let outer = self.0.take();
        ROUTE_SITE.with(|m| *m.borrow_mut() = outer);
    }
}

thread_local! {
    static TURN_ROW: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}

/// The keyed row a row kernel's mailbox message steps as its own (P-058 L6), the first it steps there unless the message
/// names it: a park of the message holds that instance, not the whole kernel.
struct TurnRow(Option<(String, String)>);

impl TurnRow {
    fn enter(row: Option<(String, String)>) -> Self {
        TurnRow(TURN_ROW.with(|m| m.replace(row)))
    }

    fn current() -> Option<(String, String)> {
        TURN_ROW.with(|m| m.borrow().clone())
    }

    /// Whether this message's own instance is known and is not `(trait_name, row)`.
    fn is_other(trait_name: &str, row: &str) -> bool {
        TURN_ROW.with(|m| m.borrow().as_ref().is_some_and(|(own_trait, own_row)| own_trait != trait_name || own_row != row))
    }

    /// `(trait_name, row)` is this message's own instance: the first claimed, or the one already claimed.
    fn claim(trait_name: &str, row: &str) -> bool {
        TURN_ROW.with(|m| {
            let mut held = m.borrow_mut();
            match held.as_ref() {
                Some((own_trait, own_row)) => own_trait == trait_name && own_row == row,
                None => {
                    *held = Some((trait_name.to_string(), row.to_string()));
                    true
                }
            }
        })
    }
}

impl Drop for TurnRow {
    fn drop(&mut self) {
        let outer = self.0.take();
        TURN_ROW.with(|m| *m.borrow_mut() = outer);
    }
}

thread_local! {
    static ROW_DISPATCH: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}

/// The keyed row a dispatch addressed to it runs for as that row kernel's mailbox message (P-058 L8b), until its start
/// claims it.
struct RowDispatch(Option<(String, String)>);

impl RowDispatch {
    fn enter(row: Option<(String, String)>) -> Self {
        RowDispatch(ROW_DISPATCH.with(|m| m.replace(row)))
    }

    /// Whether this thread's row dispatch is `(trait_name, row)`'s: claimed once, so a dispatch its run starts is not.
    fn claim(trait_name: &str, row: &str) -> bool {
        ROW_DISPATCH.with(|m| {
            let mut held = m.borrow_mut();
            let mine = held.as_ref().is_some_and(|(own_trait, own_row)| own_trait == trait_name && own_row == row);
            if mine {
                *held = None;
            }
            mine
        })
    }
}

impl Drop for RowDispatch {
    fn drop(&mut self) {
        let outer = self.0.take();
        ROW_DISPATCH.with(|m| *m.borrow_mut() = outer);
    }
}

thread_local! {
    static MAILBOX_TURN: std::cell::Cell<Option<MailboxTurn>> = const { std::cell::Cell::new(None) };
    /// The session turn a dispatch that just parked on a call keeps, from its drive to its runner's park in the same
    /// turn (P5-4).
    static PARKING: std::cell::RefCell<Option<SessionCallTurn>> = const { std::cell::RefCell::new(None) };
}

/// Hand the session turn a dispatch keeps while parked on a call to the park its runner makes next on this thread.
pub(crate) fn stash_parked_session_turn(turn: Option<SessionCallTurn>) {
    let earlier = PARKING.with(|held| held.replace(turn));
    drop(earlier);
}

fn take_parked_session_turn() -> Option<SessionCallTurn> {
    PARKING.with(|held| held.borrow_mut().take())
}

/// The owner's mailbox message this thread runs: which pool's mailbox, whether its message is driven through its
/// runner's turn and so parks on a call (P-058 L1) or, when it cannot park, may give the mailbox up while it waits,
/// whether it has, and what kind of message it is.
#[derive(Clone, Copy)]
struct MailboxTurn {
    pool: usize,
    to: Option<usize>,
    parkable: bool,
    lent: bool,
    kind: MessageKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageKind {
    Completion,
    TickPass,
    Other,
    /// A store ask frame's message (P-058 L5): it parks on its frame, holding no owner.
    Frame,
}

/// This thread runs a mailbox message until the guard drops.
struct InMailboxTurn(Option<MailboxTurn>);

impl InMailboxTurn {
    fn enter(turn: MailboxTurn) -> Self {
        InMailboxTurn(MAILBOX_TURN.with(|held| held.replace(Some(turn))))
    }

    fn current() -> bool {
        MAILBOX_TURN.with(|held| held.get().is_some())
    }

    /// Whether the message gave its mailbox up: another thread runs the mailbox now.
    fn lent() -> bool {
        MAILBOX_TURN.with(|held| held.get().is_some_and(|turn| turn.lent))
    }
}

impl Drop for InMailboxTurn {
    fn drop(&mut self) {
        let outer = self.0;
        MAILBOX_TURN.with(|held| held.set(outer));
    }
}

/// The lane reservation a mailbox message was picked with, given up when the message ends if it never took the lane.
struct Unreserve(Arc<RuntimeKernel>);

impl Drop for Unreserve {
    fn drop(&mut self) {
        self.0.lane.unreserve();
    }
}

/// This thread runs a store ask frame's message on the row kernel the frame's key chose until the guard drops: the
/// frame's work is the program's own, so what it reaches outside the frame is owned as from the program's kernel.
pub(super) struct FrameWork(Option<String>);

impl FrameWork {
    /// A frame's message whose frame no store call is known by.
    #[cfg(test)]
    fn enter() -> Self {
        Self::enter_frame("")
    }

    fn enter_frame(frame: &str) -> Self {
        FrameWork(FRAME_WORK.with(|m| m.replace(Some(frame.to_string()))))
    }

    fn current() -> bool {
        FRAME_WORK.with(|m| m.borrow().is_some())
    }

    /// Whether this thread runs store ask `frame`'s message.
    fn is(frame: &str) -> bool {
        FRAME_WORK.with(|m| m.borrow().as_deref() == Some(frame))
    }
}

impl Drop for FrameWork {
    fn drop(&mut self) {
        let outer = self.0.take();
        FRAME_WORK.with(|m| *m.borrow_mut() = outer);
    }
}

/// What this thread steps on another owner it steps in place, never calls, until the guard drops: a message an owner's
/// or a store frame's mailbox holds (the thread holds that mailbox, which a call could wait on), and a child run of
/// EXEC-CONC-1a (a call would wait out its row's I/O, which the child exists to overlap with its siblings').
pub(super) struct StepsInPlace(bool);

impl StepsInPlace {
    /// A child run's (EXEC-CONC-1a), as it stepped before P-058 L7 made a child's crossing a call.
    #[cfg(test)]
    pub(super) fn enter() -> Self {
        StepsInPlace(IN_PLACE.with(|m| m.replace(true)))
    }

    /// A mailbox message's.
    fn message() -> Self {
        StepsInPlace(IN_PLACE.with(|m| m.replace(true)))
    }

    fn current() -> bool {
        IN_PLACE.with(std::cell::Cell::get)
    }
}

impl Drop for StepsInPlace {
    fn drop(&mut self) {
        let outer = self.0;
        IN_PLACE.with(|m| m.set(outer));
    }
}

/// Run detached work on this thread until the guard drops: its deliveries to other owners are sent, not awaited.
pub struct DetachedScope(bool);

impl DetachedScope {
    pub fn enter() -> Self {
        Self::set(true)
    }

    /// Run this thread detached or not, as a run that carries it says, until the guard drops.
    pub(crate) fn set(detached: bool) -> Self {
        DetachedScope(DETACHED.with(|d| d.replace(detached)))
    }

    /// Whether this thread runs detached work now.
    pub(crate) fn current() -> bool {
        DETACHED.with(std::cell::Cell::get)
    }
}

impl Drop for DetachedScope {
    fn drop(&mut self) {
        let outer = self.0;
        DETACHED.with(|d| d.set(outer));
    }
}

/// One owner's mailbox: messages in arrival order, and whether it is on a scheduler's run queue or in a turn (it is on
/// at most one queue, so one thread runs its messages at a time).
#[derive(Default)]
struct Mailbox {
    queue: orbital_core_base::sync::Mutex<(VecDeque<OwnerMessage>, bool)>,
    /// Its last scan met a completion, which may wait on a session's turn: a session turn's end wakes it.
    completions: std::sync::atomic::AtomicBool,
}

/// An owner's mailbox as a scheduler thread runs it: one message per turn.
struct MailboxRun {
    pool: std::sync::Weak<OwnerPool>,
    to: Option<usize>,
}

impl Runnable for MailboxRun {
    fn turn(&self) -> TurnEnd {
        self.pool.upgrade().map_or(TurnEnd::Empty, |pool| pool.drain_turn(self.to, super::scheduler::MESSAGES_PER_TURN))
    }

    fn label(&self) -> String {
        owner_label(self.to)
    }

    fn abandoned(&self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.mailbox(self.to).queue.lock().1 = false;
            pool.wake();
        }
    }
}

/// A store ask frame's mailbox as a scheduler thread runs it: one message per turn.
struct FrameRun {
    pool: std::sync::Weak<OwnerPool>,
    frame: String,
}

impl Runnable for FrameRun {
    fn turn(&self) -> TurnEnd {
        self.pool.upgrade().map_or(TurnEnd::Empty, |pool| pool.drain_frame_turn(&self.frame, super::scheduler::MESSAGES_PER_TURN))
    }

    fn label(&self) -> String {
        format!("frame:{}", self.frame)
    }

    fn abandoned(&self) {
        let Some(pool) = self.pool.upgrade() else { return };
        let start = {
            let mut frames = pool.frames.lock();
            match frames.iter().position(|held| held.frame == self.frame) {
                Some(at) if frames[at].held || frames[at].parked => {
                    frames[at].queued = false;
                    false
                }
                Some(at) if frames[at].queue.is_empty() => {
                    frames.remove(at);
                    false
                }
                Some(_) => true,
                None => false,
            }
        };
        if start {
            pool.start_frame(&self.frame);
        }
    }
}

/// The scheduler kernels that run viewers' sessions and program-wide rows (EXEC-CONC-10), one mailbox each and one for
/// the program's own kernel. The first `sessions` schedulers run sessions, the rest rows (owner 2026-11-30), so a row's
/// lane is never one a viewer's dispatch holds. A row is pinned to one row scheduler by its trait and key, so its
/// deliveries stay FIFO and only that scheduler ever steps it.
pub(crate) struct OwnerPool {
    schedulers: Vec<Arc<RuntimeKernel>>,
    sessions: usize,
    /// Each scheduler's row turn, apart from its lane: a unit on one of its rows holds it for that unit only, so a
    /// viewer's dispatch, which holds its own scheduler's lane throughout, never waits on another viewer's lane.
    row_lanes: Vec<Arc<super::lane::DispatchLane>>,
    mailboxes: Vec<Mailbox>,
    program_mailbox: Mailbox,
    /// One mailbox per store ask frame with work in flight (EXEC-STORE-4): a driver's deferred work is the frame's
    /// messages, run in arrival order by one worker at a time on the row kernel the frame's key hashes to, apart from
    /// any owner a blocked asker holds and never on the program's lane.
    frames: orbital_core_base::sync::Mutex<Vec<FrameMailbox>>,
    program: std::sync::Weak<RuntimeKernel>,
    runner: std::sync::Weak<dyn OwnerRunner>,
    /// The sessions with a dispatch waiting on a call, its kernel's lane given up meanwhile (owner 2026-11-30, Q1): no
    /// other dispatch, completion or tick of such a session runs until that call has its reply.
    session_calls: orbital_core_base::sync::Mutex<SessionCalls>,
    session_free: orbital_core_base::sync::Condvar,
    calls: orbital_core_base::sync::Mutex<CallCounts>,
    /// Which run queue this pool's mailboxes start on, so the pools of a process spread over the scheduler's queues.
    id: u64,
    /// A tick pass is queued on the program's mailbox or running.
    tick_pending: std::sync::atomic::AtomicBool,
    /// The due ticks a tick pass sent the program's mailbox (P-058 L4).
    due_ticks: DueTicks,
    /// Viewers' dispatches sent to session kernels and not answered, and the viewers with one running (P5-3).
    viewer_dispatches: super::viewer_dispatch::ViewerBook,
    /// Viewers' dispatches parked on a store call, which gave their scheduler thread back (P5-4): each goes to the front
    /// of its owner's mailbox once its call's reply lands.
    parked: orbital_core_base::sync::Mutex<ParkedTurns>,
    lock_path: Arc<super::lane::LockPathCounts>,
    parks: ParkCounts,
    /// The latest parks, numbered in order, each with the call it waits on.
    park_log: orbital_core_base::sync::Mutex<(u64, VecDeque<(u64, String)>)>,
}

/// The dispatches parked on calls, by park, each with the owner whose mailbox its rest goes back to.
#[derive(Default)]
struct ParkedTurns {
    next: u64,
    turns: Vec<(u64, Option<usize>, YieldedTurn)>,
    /// The parks of store frames' messages, by park: each goes back to the front of its frame's mailbox (P-058 L5).
    frames: std::collections::HashMap<u64, String>,
}

/// The hold table (P-058 L1): each session's dispatches waiting on a call, the program's and each row kernel's
/// (by index) parked mailbox turns, and the dispatches waiting for such a session's turn.
#[derive(Default)]
struct SessionCalls {
    waiting: std::collections::HashMap<String, usize>,
    owners: std::collections::HashMap<Option<usize>, usize>,
    blocked: usize,
    /// The instances parked called units hold (P-058 L2): no call to one runs until its unit's rest has run.
    instances: Vec<HeldInstance>,
    /// The row instances parked row kernel turns hold, by row kernel (P-058 L6): only that instance's messages wait.
    rows: Vec<(usize, String, String)>,
}

/// An instance a called unit parked on its kernel holds, and the store call it waits on.
struct HeldInstance {
    to: Option<usize>,
    trait_name: String,
    row: String,
    waits_on: Option<String>,
}

/// The owner a parked or waiting turn holds: no other message of that owner but a call runs until it is given back.
pub(crate) enum Hold {
    Session(String),
    Program,
    Row(usize),
    /// One row instance `(trait, row)` of row kernel `index` (P-058 L6).
    Instance(usize, String, String),
}

impl Hold {
    /// The kernel a program or row hold is keyed by.
    fn owner(&self) -> Option<usize> {
        match self {
            Hold::Row(index) | Hold::Instance(index, ..) => Some(*index),
            Hold::Session(_) | Hold::Program => None,
        }
    }
}

impl std::fmt::Display for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Hold::Session(session) => write!(f, "session {session}"),
            Hold::Program => f.write_str("program"),
            Hold::Row(index) => write!(f, "scheduler-{index}"),
            Hold::Instance(index, trait_name, row) => write!(f, "scheduler-{index} {trait_name}#{row}"),
        }
    }
}

/// An owner's turn kept by its message while that message waits on a call; dropping it gives the turn back.
pub(crate) struct SessionCallTurn {
    pool: Arc<OwnerPool>,
    hold: Hold,
    /// The kernel whose mailbox holds the owner's messages.
    to: Option<usize>,
    /// The instance a parked called unit holds besides its owner (P-058 L2).
    instance: Option<(String, String)>,
}

impl SessionCallTurn {
    /// The row instance a parked row kernel turn holds (P-058 L6), which its rest steps as its own again.
    fn held_row(&self) -> Option<(String, String)> {
        match &self.hold {
            Hold::Instance(_, trait_name, row) => Some((trait_name.clone(), row.clone())),
            _ => None,
        }
    }
}

impl Drop for SessionCallTurn {
    fn drop(&mut self) {
        let session = {
            let mut calls = self.pool.session_calls.lock();
            if let Some((trait_name, row)) = self.instance.take() {
                if let Some(at) = calls.instances.iter().position(|held| held.to == self.to && held.trait_name == trait_name && held.row == row) {
                    calls.instances.swap_remove(at);
                }
            }
            match &self.hold {
                Hold::Session(session) => {
                    if let Some(count) = calls.waiting.get_mut(session) {
                        *count -= 1;
                        if *count == 0 {
                            calls.waiting.remove(session);
                        }
                    }
                    self.pool.session_free.notify_all();
                    true
                }
                Hold::Instance(index, trait_name, row) => {
                    if let Some(at) = calls.rows.iter().position(|(at, held_trait, held_row)| at == index && held_trait == trait_name && held_row == row) {
                        calls.rows.swap_remove(at);
                    }
                    false
                }
                Hold::Program | Hold::Row(_) => {
                    let owner = self.hold.owner();
                    if let Some(count) = calls.owners.get_mut(&owner) {
                        *count -= 1;
                        if *count == 0 {
                            calls.owners.remove(&owner);
                        }
                    }
                    false
                }
            }
        };
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        if session {
            self.pool.wake_after_session_turn(self.to);
        } else {
            self.pool.wake_mailbox(self.to);
        }
    }
}

struct FrameMailbox {
    frame: String,
    queue: VecDeque<FrameMessage>,
    /// The frame's driver pass runs on the asker's thread, which holds the mailbox until it ends: no worker drains it.
    held: bool,
    /// On a scheduler's run queue or in a turn.
    queued: bool,
    /// A message of the frame is parked on a call (P-058 L5): nothing else of the frame runs before its rest.
    parked: bool,
    /// When its driver's pass was sent, until the pass starts.
    pass_sent_ns: Option<u64>,
}

/// What a store ask frame's mailbox holds: its driver's first pass, then the completions of the asks its work made.
pub(crate) enum FrameMessage {
    Pass(Box<super::store_park::DriverPass>),
    Completion(OwnerCompletion),
    /// The rest of the frame's pass, which its turn yielded (P5-1b): at the front of the frame's mailbox.
    Continue(Box<YieldedTurn>),
}

/// A store ask frame's mailbox held by the thread running its driver's pass in place; dropping it lets a worker drain
/// what queued meanwhile.
pub(crate) struct FrameHold {
    pool: std::sync::Weak<OwnerPool>,
    frame: String,
}

impl Drop for FrameHold {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.release_frame(&self.frame);
        }
    }
}

static NEXT_POOL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many schedulers run sessions, and as many again rows: one per core the program kernel does not already hold, at
/// least one.
fn scheduler_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 9) - 1
}

impl OwnerPool {
    fn session_scheduler(&self, session: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "session".hash(&mut hasher);
        session.hash(&mut hasher);
        (hasher.finish() % self.sessions as u64) as usize
    }

    fn scheduler_of(&self, trait_name: &str, row: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        trait_name.hash(&mut hasher);
        row.hash(&mut hasher);
        self.sessions + (hasher.finish() % (self.schedulers.len() - self.sessions) as u64) as usize
    }

    /// The row kernel a store ask frame's messages step on: its key hashed onto the row kernels, so independent asks
    /// run in parallel and none waits on the program's lane.
    fn frame_scheduler(&self, frame: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "frame".hash(&mut hasher);
        frame.hash(&mut hasher);
        self.sessions + (hasher.finish() % (self.schedulers.len() - self.sessions) as u64) as usize
    }

    fn mailbox(&self, to: Option<usize>) -> &Mailbox {
        match to {
            Some(index) => &self.mailboxes[index],
            None => &self.program_mailbox,
        }
    }

    fn kernel(&self, to: Option<usize>) -> Option<Arc<RuntimeKernel>> {
        match to {
            Some(index) => self.schedulers.get(index).cloned(),
            None => self.program.upgrade(),
        }
    }

    /// Whether this thread holds `to`'s lane.
    fn lane_held_here(&self, to: Option<usize>) -> bool {
        self.kernel(to).is_some_and(|kernel| kernel.lane.holder_here().is_some())
    }

    /// Whether this thread holds a scheduler kernel's lane or a row turn of this pool, held, re-entered or answering a
    /// parked holder's ask (each lane records the thread that holds it through enter, drop, park and resume).
    fn lane_here(&self) -> bool {
        self.schedulers.iter().any(|kernel| kernel.lane.holder_here().is_some()) || self.row_lanes.iter().any(|lane| lane.holder_here().is_some())
    }

    /// Hold `to`'s turn: no other dispatch steps that owner's state until the guard drops. A scheduler's turn is its
    /// row turn (every delivery another kernel hands it is to a row); the program's is its lane.
    pub(crate) fn owner_turn(&self, to: Option<usize>) -> Result<super::lane::LaneGuard, KernelError> {
        match to {
            Some(index) => self.row_lanes.get(index).ok_or_else(|| KernelError::Internal("an owner kernel ended".to_string()))?.enter(None),
            None => self.kernel(None).ok_or_else(|| KernelError::Internal("an owner kernel ended".to_string()))?.lane.enter(None),
        }
    }

    pub(crate) fn send(self: &Arc<Self>, to: Option<usize>, message: OwnerMessage) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, to = ?to, "owner message");
        let start = {
            let mut held = self.mailbox(to).queue.lock();
            if held.0.len() >= MAILBOX_BOUND {
                drop(held);
                Self::refuse(to, message);
                return;
            }
            held.0.push_back(message);
            !std::mem::replace(&mut held.1, true)
        };
        if start {
            self.start(to);
        }
    }

    /// Put `turn` at the front of `to`'s mailbox, past its bound: it is not new mail but the rest of the message in hand.
    fn send_front(self: &Arc<Self>, to: Option<usize>, turn: Box<YieldedTurn>) {
        let resumes = turn.resume.is_some();
        let start = {
            let mut held = self.mailbox(to).queue.lock();
            held.0.push_front(OwnerMessage::Continue(turn));
            !std::mem::replace(&mut held.1, true)
        };
        match (start, resumes) {
            (true, true) => self.start_next(to),
            (true, false) => self.start(to),
            _ => {}
        }
    }

    /// Park `turn`, whose dispatch waits on `call`, for `to`'s mailbox: once the call's reply lands, whatever lands it
    /// puts the turn at the front of that mailbox.
    fn park(self: &Arc<Self>, to: Option<usize>, turn: YieldedTurn, call: &super::store_park::StoreCall) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), call = %call.key(), "owner:parked-on-call");
        self.park_until(to, None, turn, |wake| call.when_ready(wake));
    }

    /// Park `turn`, whose dispatch waits on the reply to a call it sent another owner (P5-4), as [`Self::park`] does.
    fn park_on_owner_call(self: &Arc<Self>, to: Option<usize>, turn: YieldedTurn, slot: &CalledSlot) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), what = %turn.what, "owner:parked-on-owner-call");
        self.park_until(to, None, turn, |wake| slot.when_ready(wake));
    }

    /// Park `turn`, a message of store ask `frame` run on kernel `to` that waits on a call (P-058 L5): the frame's mailbox
    /// runs nothing else until its rest, which goes to the front of the frame's mailbox once the call has its reply.
    fn park_frame(self: &Arc<Self>, frame: &str, to: Option<usize>, turn: YieldedTurn, when_ready: impl FnOnce(super::store_park::Wake)) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame, what = %turn.what, "owner:frame-parked");
        {
            let mut frames = self.frames.lock();
            match frames.iter_mut().find(|held| held.frame == frame) {
                Some(held) => held.parked = true,
                None => frames.push(FrameMailbox { frame: frame.to_string(), queue: VecDeque::new(), held: false, queued: false, parked: true, pass_sent_ns: None }),
            }
        }
        self.park_until(to, Some(frame.to_string()), turn, when_ready);
    }

    /// Keep `what` as the latest park, numbered; the oldest of more than [`PARK_LOG`] goes.
    fn log_park(&self, what: String) {
        let mut log = self.park_log.lock();
        log.0 += 1;
        let at = log.0;
        if log.1.len() >= PARK_LOG {
            log.1.pop_front();
        }
        log.1.push_back((at, what));
    }

    fn park_until(self: &Arc<Self>, to: Option<usize>, frame: Option<String>, mut turn: YieldedTurn, when_ready: impl FnOnce(super::store_park::Wake)) {
        turn.parked_ns = super::lane::clock_ns();
        let id = {
            let mut parked = self.parked.lock();
            let id = parked.next;
            parked.next += 1;
            if let Some(frame) = frame {
                parked.frames.insert(id, frame);
            }
            parked.turns.push((id, to, turn));
            id
        };
        let pool = Arc::downgrade(self);
        when_ready(Box::new(move || {
            if let Some(pool) = pool.upgrade() {
                pool.unpark(id);
            }
        }));
    }

    fn unpark(self: &Arc<Self>, id: u64) {
        let (woken, frame) = {
            let mut parked = self.parked.lock();
            let frame = parked.frames.remove(&id);
            (parked.turns.iter().position(|(at, _, _)| *at == id).map(|at| parked.turns.swap_remove(at)), frame)
        };
        if let Some(frame) = frame {
            if let Some((_, _, mut turn)) = woken {
                turn.resume = Some(Resume { landed_ns: super::lane::clock_ns(), held_by_lane: std::sync::atomic::AtomicBool::new(false) });
                self.send_frame_front(&frame, Box::new(turn));
            }
            return;
        }
        if let Some((_, to, mut turn)) = woken {
            if !turn.abandoned {
                let landed_ns = super::lane::clock_ns();
                if turn.viewer {
                    self.viewer_dispatches.times.parked.since(turn.parked_ns);
                }
                turn.resume = Some(Resume { landed_ns, held_by_lane: std::sync::atomic::AtomicBool::new(false) });
            }
            self.send_front(to, Box::new(turn));
        }
    }

    /// `session` ended while dispatches of its were parked on calls: each is dropped now, its waiter answered with the
    /// error and the session's turn given back; what is left waits for its call only to end the call's frame.
    fn abandon_parked_of(&self, session: &str) {
        let dropped: Vec<(Box<dyn std::any::Any + Send>, Option<SessionCallTurn>)> = {
            let mut parked = self.parked.lock();
            // A store frame's parked message is the program's work, whoever asked the store (P-058 L5): it stays.
            let ParkedTurns { turns, frames, .. } = &mut *parked;
            turns
                .iter_mut()
                .filter(|(id, _, turn)| !frames.contains_key(id) && !turn.abandoned && !turn.completion && turn.continuation.run.session() == Some(session))
                .map(|(_, _, turn)| {
                    turn.abandoned = true;
                    let held: Box<dyn std::any::Any + Send> = Box::new(());
                    (std::mem::replace(&mut turn.held, held), turn.session_turn.take())
                })
                .collect()
        };
        if !dropped.is_empty() {
            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, session, parked = dropped.len(), "owner: a parked dispatch's session ended; the dispatch is dropped");
        }
        drop(dropped);
    }

    /// Put `turn` at the front of `frame`'s mailbox, past its bound.
    fn send_frame_front(self: &Arc<Self>, frame: &str, turn: Box<YieldedTurn>) {
        let start = {
            let mut frames = self.frames.lock();
            match frames.iter_mut().find(|held| held.frame == frame) {
                Some(held) => {
                    held.queue.push_front(FrameMessage::Continue(turn));
                    held.parked = false;
                    !held.held && !std::mem::replace(&mut held.queued, true)
                }
                None => {
                    frames.push(FrameMailbox { frame: frame.to_string(), queue: VecDeque::from([FrameMessage::Continue(turn)]), held: false, queued: true, parked: false, pass_sent_ns: None });
                    true
                }
            }
        };
        if start {
            self.start_frame(frame);
        }
    }

    /// A message `to`'s full mailbox refuses: reported, and a call answered with the refusal.
    fn refuse(to: Option<usize>, message: OwnerMessage) {
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), message = %message.point(), bound = MAILBOX_BOUND, "an owner's mailbox is full: the message is refused");
        match message {
            OwnerMessage::Call(_, call) => call.end(super::call::Down::Refused(refused_text())),
            OwnerMessage::Dispatch(message) => message.reply.send(Err(crate::resumable::DispatchError::Kernel(refused_call()))),
            _ => {}
        }
    }

    /// Start a drain of every idle mailbox that holds messages: a dispatch whose completions were postponed has ended.
    pub(crate) fn wake(self: &Arc<Self>) {
        for to in std::iter::once(None).chain((0..self.mailboxes.len()).map(Some)) {
            let start = {
                let mut held = self.mailbox(to).queue.lock();
                !held.0.is_empty() && !std::mem::replace(&mut held.1, true)
            };
            if start {
                self.start(to);
            }
        }
    }

    /// Start a drain of `to`'s mailbox when it is idle and holds messages.
    fn wake_mailbox(self: &Arc<Self>, to: Option<usize>) {
        let start = {
            let mut held = self.mailbox(to).queue.lock();
            !held.0.is_empty() && !std::mem::replace(&mut held.1, true)
        };
        if start {
            self.start(to);
        }
    }

    /// A session's turn came back: wake its own kernel's mailbox, whose dispatches, ticks and end wait on it, and each
    /// mailbox whose last scan met a completion, which may wait on it (a keyed ask completes where its row lives). No
    /// other message waits on a session's turn.
    fn wake_after_session_turn(self: &Arc<Self>, own: Option<usize>) {
        let mut woken = 0u64;
        for to in std::iter::once(None).chain((0..self.mailboxes.len()).map(Some)) {
            if to != own && !self.mailbox(to).completions.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            woken += 1;
            self.wake_mailbox(to);
        }
        self.parks.session_turn_wakes.fetch_add(woken, std::sync::atomic::Ordering::Relaxed);
    }

    /// Put `to`'s mailbox, just marked running, on a scheduler's run queue.
    fn start(self: &Arc<Self>, to: Option<usize>) {
        let run: super::scheduler::Ready = Arc::new(MailboxRun { pool: Arc::downgrade(self), to });
        self.enqueue(run, to.map_or(0, |index| index + 1));
    }

    /// [`Self::start`] for a mailbox a landed reply made ready: on a scheduler thread it runs there as soon as the turn
    /// that landed the reply ends (its run-next slot). Off the scheduler threads, and under a controlled schedule, which
    /// decides every pick itself, it is queued as any start is.
    fn start_next(self: &Arc<Self>, to: Option<usize>) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if super::scheduler::on_scheduler_thread() && self.program.upgrade().is_some_and(|program| program.followed_schedule().is_none()) {
            let run: super::scheduler::Ready = Arc::new(MailboxRun { pool: Arc::downgrade(self), to });
            match super::scheduler::Schedulers::shared().run_next(run) {
                Ok(()) => ParkCounts::note(&self.parks.run_next),
                Err(run) => self.enqueue(run, to.map_or(0, |index| index + 1)),
            }
            return;
        }
        self.start(to);
    }

    /// Put `run` on the run queue `home` names among this pool's, or, under a controlled schedule that picks, on that
    /// schedule's one picking thread. A host with no threads serves no owners ([`RuntimeKernel::serve_owners`]); were
    /// one to, the mailbox runs here.
    fn enqueue(self: &Arc<Self>, run: super::scheduler::Ready, home: usize) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        {
            if let Some(schedule) = self.program.upgrade().and_then(|program| program.followed_schedule()).filter(|schedule| schedule.picks()) {
                schedule.offer(run);
                return;
            }
            let home = usize::try_from(self.id).unwrap_or_default().wrapping_mul(31).wrapping_add(home);
            if let Err(run) = super::scheduler::Schedulers::shared().enqueue(run, home) {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, runnable = %run.label(), "no scheduler thread runs: a mailbox's messages run on the thread that sent them");
                while run.turn() == TurnEnd::More {}
            }
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        {
            let _ = home;
            while run.turn() == TurnEnd::More {}
        }
    }

    fn session_waits(&self, session: &str) -> bool {
        self.session_calls.lock().waiting.contains_key(session)
    }

    /// Whether a parked turn holds `to`, the program's kernel or a row kernel (P-058 L1); a session kernel's holds are
    /// its sessions'.
    fn owner_held(&self, to: Option<usize>) -> bool {
        if to.is_some_and(|index| index < self.sessions) {
            return false;
        }
        self.session_calls.lock().owners.contains_key(&to)
    }

    /// Whether a called unit parked on `to` holds `trait_name`'s instance `row` (P-058 L2).
    fn instance_held(&self, to: Option<usize>, trait_name: &str, row: &str) -> bool {
        let calls = self.session_calls.lock();
        !calls.instances.is_empty() && calls.instances.iter().any(|held| held.to == to && held.trait_name == trait_name && held.row == row)
    }

    /// The row instances of row kernel `to` parked turns hold (P-058 L6).
    fn held_rows(&self, to: Option<usize>) -> Vec<(String, String)> {
        let Some(index) = to.filter(|index| *index >= self.sessions) else { return Vec::new() };
        let calls = self.session_calls.lock();
        calls.rows.iter().filter(|(at, _, _)| *at == index).map(|(_, trait_name, row)| (trait_name.clone(), row.clone())).collect()
    }

    /// Whether a parked turn of row kernel `to` holds `trait_name`'s instance `row`, as its own row or strictly.
    fn row_held(&self, to: Option<usize>, trait_name: &str, row: &str) -> bool {
        let Some(index) = to else { return false };
        let calls = self.session_calls.lock();
        calls.rows.iter().any(|(at, held_trait, held_row)| *at == index && held_trait == trait_name && held_row == row)
            || calls.instances.iter().any(|held| held.to == to && held.trait_name == trait_name && held.row == row)
    }

    /// Whether `message`, for a row kernel whose parked turns hold `rows`, steps one of them: it waits for that turn's
    /// rest (P-058 L6). One whose row is not known here waits while any is held.
    fn message_held(rows: &[(String, String)], message: &OwnerMessage) -> bool {
        if rows.is_empty() {
            return false;
        }
        let held = |trait_name: &str, row: &str| rows.iter().any(|(held_trait, held_row)| held_trait == trait_name && held_row == row);
        match message {
            OwnerMessage::Deliver(_, Some(at)) => held(&at.0, &at.1),
            OwnerMessage::Deliver(items, None) => items.front().is_none_or(|item| item.listen_key.is_some() || held(&item.trait_name, item.row.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON))),
            OwnerMessage::Tick { trait_name, rows: ticked, .. } => ticked.is_empty() || ticked.iter().any(|(_, row)| held(trait_name, row)),
            OwnerMessage::Completion(completion) => held(&completion.site.trait_name, &completion.site.entity_id),
            OwnerMessage::Dispatch(message) => message.dispatch.target.as_ref().is_none_or(|(trait_name, row)| held(trait_name, row)),
            _ => true,
        }
    }

    /// The store call a called unit parked on `to` holding `trait_name`'s instance `row` waits on, when this thread runs
    /// that call's frame's work: the frame reaching that instance waits on its own waiter (P-058 L2, cycle 4).
    fn instance_waits_on_this_frame(&self, to: Option<usize>, trait_name: &str, row: &str) -> Option<String> {
        let calls = self.session_calls.lock();
        calls
            .instances
            .iter()
            .find(|held| held.to == to && held.trait_name == trait_name && held.row == row)
            .and_then(|held| held.waits_on.clone())
            .filter(|frame| FrameWork::is(frame))
    }

    /// Block until no dispatch of `session` waits on a call.
    fn wait_session_free(&self, session: &str) {
        let mut calls = self.session_calls.lock();
        if !calls.waiting.contains_key(session) {
            return;
        }
        calls.blocked += 1;
        let _blocked = super::scheduler::Blocking::enter(super::scheduler::BlockKind::SessionTurn);
        while calls.waiting.contains_key(session) {
            self.session_free.wait(&mut calls);
        }
        calls.blocked -= 1;
    }

    /// Hand `run` to `frame`'s mailbox; the first message of an idle frame puts it on a scheduler's run queue.
    fn send_to_frame(self: &Arc<Self>, frame: &str, run: FrameMessage) {
        let start = {
            let mut frames = self.frames.lock();
            if frames.iter().any(|held| held.frame == frame && held.queue.len() >= MAILBOX_BOUND) {
                drop(frames);
                self.refuse_frame(frame, run);
                return;
            }
            let pass_sent_ns = matches!(run, FrameMessage::Pass(_)).then(super::lane::clock_ns);
            match frames.iter_mut().find(|held| held.frame == frame) {
                Some(held) => {
                    held.queue.push_back(run);
                    held.pass_sent_ns = pass_sent_ns.or(held.pass_sent_ns);
                    !held.held && !std::mem::replace(&mut held.queued, true)
                }
                None => {
                    frames.push(FrameMailbox { frame: frame.to_string(), queue: VecDeque::from([run]), held: false, queued: true, parked: false, pass_sent_ns });
                    true
                }
            }
        };
        if start {
            self.start_frame(frame);
        }
    }

    /// A message `frame`'s full mailbox refuses, reported; a driver's pass refused fails the ask's call, as a pass that
    /// failed does, so its asker never waits on a pass that will not run.
    fn refuse_frame(&self, frame: &str, run: FrameMessage) {
        let what = match &run {
            FrameMessage::Pass(_) => "pass".to_string(),
            FrameMessage::Completion(completion) => format!("completion:{}:{}", completion.kind.as_str(), completion.key),
            FrameMessage::Continue(turn) => format!("continue:{}", turn.what),
        };
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame, message = %what, bound = MAILBOX_BOUND, "a store frame's mailbox is full: the message is refused");
        if let (FrameMessage::Pass(pass), Some(program)) = (run, self.program.upgrade()) {
            program.fail_driver_pass(&pass.call, super::call::Down::Refused(refused_text()));
        }
    }

    /// Hold `frame`'s mailbox for a driver pass run on this thread: what is sent to it waits until the hold drops.
    fn hold_frame(self: &Arc<Self>, frame: &str) -> FrameHold {
        let mut frames = self.frames.lock();
        match frames.iter_mut().find(|held| held.frame == frame) {
            Some(held) => held.held = true,
            None => frames.push(FrameMailbox { frame: frame.to_string(), queue: VecDeque::new(), held: true, queued: false, parked: false, pass_sent_ns: None }),
        }
        FrameHold { pool: Arc::downgrade(self), frame: frame.to_string() }
    }

    fn release_frame(self: &Arc<Self>, frame: &str) {
        let start = {
            let mut frames = self.frames.lock();
            let Some(at) = frames.iter().position(|held| held.frame == frame) else { return };
            frames[at].held = false;
            if frames[at].queue.is_empty() {
                frames.remove(at);
                false
            } else {
                !std::mem::replace(&mut frames[at].queued, true)
            }
        };
        if start {
            self.start_frame(frame);
        }
    }

    /// Start a drain of every idle frame mailbox with messages that steps on row kernel `index`: its lane was freed.
    fn wake_frames_on(self: &Arc<Self>, index: usize) {
        let woken: Vec<String> = {
            let mut frames = self.frames.lock();
            frames
                .iter_mut()
                .filter(|held| !held.held && !held.queued && !held.queue.is_empty() && self.frame_scheduler(&held.frame) == index)
                .map(|held| {
                    held.queued = true;
                    held.frame.clone()
                })
                .collect()
        };
        for frame in woken {
            self.start_frame(&frame);
        }
    }

    /// Put `frame`'s mailbox, just marked queued, on a scheduler's run queue.
    fn start_frame(self: &Arc<Self>, frame: &str) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "frame-run".hash(&mut hasher);
        frame.hash(&mut hasher);
        let run: super::scheduler::Ready = Arc::new(FrameRun { pool: Arc::downgrade(self), frame: frame.to_string() });
        self.enqueue(run, usize::try_from(hasher.finish() % 1_000_003).unwrap_or_default());
    }

    /// Run up to `budget` of `frame`'s messages in arrival order on the row kernel its key chose, each under that kernel's
    /// lane; the frame's mailbox goes once it is empty, and a held one waits for its release. A message that panics is
    /// dropped, a pass's ask failing with it, and the mailbox goes on.
    fn drain_frame_turn(&self, frame: &str, budget: usize) -> TurnEnd {
        let on = Some(self.frame_scheduler(frame));
        for _ in 0..budget.max(1) {
            let next = {
                let mut frames = self.frames.lock();
                let Some(at) = frames.iter().position(|held| held.frame == frame) else { return TurnEnd::Empty };
                if frames[at].held || frames[at].parked {
                    frames[at].queued = false;
                    return TurnEnd::Empty;
                }
                // The frame's next message waits in its mailbox while its row kernel's lane is held or reserved by another
                // message; only the rest of the pass that holds it runs (P-058 slice 1).
                if frames[at].queue.is_empty() {
                    frames.remove(at);
                    return TurnEnd::Empty;
                }
                let holder = matches!(frames[at].queue.front(), Some(FrameMessage::Continue(turn)) if turn.continuation.lane.is_some());
                let ready = holder || self.kernel(on).is_none_or(|kernel| kernel.lane.try_reserve());
                if !ready {
                    frames[at].queued = false;
                    drop(frames);
                    self.note_postponed(on, true);
                    return TurnEnd::Empty;
                }
                match frames[at].queue.pop_front() {
                    Some(run) => {
                        if let (FrameMessage::Pass(_), Some(sent)) = (&run, frames[at].pass_sent_ns.take()) {
                            self.parks.frame_pass_queue.since(sent);
                        }
                        run
                    }
                    None => return TurnEnd::Empty,
                }
            };
            let _reserved = self.kernel(on).map(Unreserve);
            let pass = matches!(next, FrameMessage::Pass(_) | FrameMessage::Continue(_)).then(super::lane::clock_ns);
            self.run_frame_message(frame, on, next);
            if let Some(began) = pass {
                self.parks.frame_pass_run.since(began);
            }
        }
        let mut frames = self.frames.lock();
        let Some(at) = frames.iter().position(|held| held.frame == frame) else { return TurnEnd::Empty };
        if frames[at].held || frames[at].parked {
            frames[at].queued = false;
            return TurnEnd::Empty;
        }
        if frames[at].queue.is_empty() {
            frames.remove(at);
            return TurnEnd::Empty;
        }
        TurnEnd::More
    }

    fn run_frame_message(&self, frame: &str, on: Option<usize>, next: FrameMessage) {
        let (Some(kernel), Some(runner)) = (self.kernel(on), self.runner.upgrade()) else { return };
        super::scheduler::note_message();
        let (point, call) = match &next {
            FrameMessage::Pass(pass) => (format!("frame:{frame}:pass"), Some(pass.call.clone())),
            FrameMessage::Completion(completion) => (format!("frame:{frame}:completion:{}:{}", completion.kind.as_str(), completion.key), None),
            FrameMessage::Continue(turn) => (format!("frame:{frame}:continue:{}", turn.what), None),
        };
        let ran = contained(|| {
            let _frame = FrameWork::enter_frame(frame);
            // A frame's message parks on the calls it waits on, holding its frame only, and calls the owners of the state
            // its work reaches (P-058 L5).
            let _in_turn = InMailboxTurn::enter(MailboxTurn { pool: self as *const Self as usize, to: on, parkable: true, lent: false, kind: MessageKind::Frame });
            let _turn = super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN);
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            kernel.schedule_note(&point);
            match next {
                FrameMessage::Pass(pass) => kernel.run_driver_pass(*pass, &*runner),
                FrameMessage::Completion(completion) => runner.run_completion(&kernel, completion, true),
                FrameMessage::Continue(mut turn) => {
                    if let Some(resume) = turn.resume.take() {
                        self.parks.resumed(&resume);
                    }
                    // A rest that parked gave its lane up: it takes it again before it goes on, as a yielded one holds it.
                    if turn.continuation.lane.is_none() {
                        let owner = turn.continuation.owner.clone();
                        if let Err(error) = owner.as_deref().unwrap_or(&*kernel).take_parked_lane(&mut turn.continuation) {
                            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame, what = %turn.what, error = %error, "a store frame's parked message could not take its lane again; it is dropped");
                            return;
                        }
                    }
                    runner.continue_turn(&kernel, *turn)
                }
            }
        });
        if let Err(cause) = ran {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame, message = %point, cause = %cause, "crashed: a store frame's message panicked; it is dropped and the frame's mailbox goes on");
            // A pass that panicked inside its runner's turn was already failed when the turn's hold dropped.
            if let Some(call) = call.filter(|call| !call.ready()) {
                kernel.fail_driver_pass(&call, super::call::Down::Crashed(format!("crashed: store driver pass for ask {} panicked: {cause}", call.key())));
            }
        }
    }

    /// Whether any owner has messages waiting or one running, or a scheduler is running a dispatch it was handed
    /// directly (a completion of its row's ask): the program has work no open call shows.
    fn busy(&self) -> bool {
        !self.frames.lock().is_empty()
            || std::iter::once(&self.program_mailbox).chain(self.mailboxes.iter()).any(|mailbox| {
            let held = mailbox.queue.lock();
            held.1 || !held.0.is_empty()
        }) || self.schedulers.iter().chain(self.program.upgrade().as_ref()).any(|kernel| kernel.lane.running())
            || self.row_lanes.iter().any(|lane| lane.running())
            || self.viewer_dispatches.open() > 0
            || !self.parked.lock().turns.is_empty()
    }

    /// The first message of `queue` in arrival order that can run now: a completion whose asking dispatch is still open
    /// is postponed and keeps its place ahead of later arrivals (Erlang's selective receive). On a scheduler kernel a
    /// message that takes the kernel's lane is postponed the same way while another holds the lane, running or parked;
    /// the lane's release wakes the mailbox (P-058 slice 1).
    fn runnable_at(&self, to: Option<usize>, queue: &VecDeque<OwnerMessage>, runner: Option<&Arc<dyn OwnerRunner>>) -> Option<usize> {
        let end_free = self.kernel(to).is_none_or(|kernel| kernel.lane.free());
        let free = to.is_none() || end_free;
        let completions = &self.mailbox(to).completions;
        let mut met_completion = false;
        let held = self.owner_held(to);
        let rows = self.held_rows(to);
        let at = queue.iter().position(|message| match (message, runner) {
            _ if Self::needs_no_lane(message) => true,
            // The rest of a message that parked on a call without its lane waits for the lane to be free: a cascade that
            // yielded keeps it, and its own rest, behind this one in the mailbox, must run first (P5-4). The program's
            // mailbox is never postponed by its lane. It runs whatever its owner's hold, which is its own (P-058 L1).
            (OwnerMessage::Continue(turn), _) if (turn.viewer || turn.session_turn.is_some()) && !turn.abandoned && turn.continuation.lane.is_none() => {
                if let (false, Some(resume)) = (free, &turn.resume) {
                    self.parks.held_by_lane(resume);
                }
                free
            }
            // A call is always admitted, held or not: the turn holding its owner may be waiting on its caller (P-058 L1). Only
            // one to an instance a parked called unit holds waits (P-058 L2).
            (OwnerMessage::Call(unit, _), _) => free && !self.instance_held(to, unit.trait_name(), unit.row()),
            _ if held || Self::message_held(&rows, message) => false,
            // Marked before the session's turn is read, so a turn given back meanwhile sees the mark and wakes this mailbox.
            (OwnerMessage::Completion(completion), Some(runner)) => {
                met_completion = true;
                completions.store(true, std::sync::atomic::Ordering::SeqCst);
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                free && !runner.completion_waits(&completion.key)
            }
            (OwnerMessage::Tick { session: Some(session), .. }, _) => free && !self.session_waits(session),
            // An end waits while any dispatch holds this kernel's lane, running or parked between yielded turns: it never blocks
            // the worker that must run that dispatch's rest (EXEC-DIST-9).
            (OwnerMessage::EndSession { session, .. }, _) => end_free && !self.session_waits(session) && !self.viewer_dispatches.active(session),
            // A viewer's dispatch waits while another of the same viewer's runs (owner 2026-11-30, Q1).
            (OwnerMessage::Dispatch(message), _) => free && !self.session_waits(&message.viewer) && !self.viewer_dispatches.active(&message.viewer),
            _ => free,
        });
        if at.is_none() && !met_completion {
            completions.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        at
    }

    /// A message that never takes its kernel's lane fresh: the rest of the dispatch that holds it, or the rest of an
    /// abandoned one.
    fn needs_no_lane(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Continue(turn) if turn.continuation.lane.is_some() || turn.abandoned)
    }

    /// Reserve `to`'s lane for the message about to run from its mailbox when that message takes it: `false` when
    /// another mailbox's message took or reserved it since the mailbox was read.
    fn reserve_lane(&self, to: Option<usize>, message: &OwnerMessage) -> bool {
        to.is_none() || Self::needs_no_lane(message) || self.kernel(to).is_none_or(|kernel| kernel.lane.try_reserve())
    }

    /// `message`, taken from its mailbox to run: a viewer's dispatch marks its viewer as running one until it ends.
    fn started(&self, mut message: OwnerMessage) -> OwnerMessage {
        if let OwnerMessage::Dispatch(dispatch) = &mut message {
            dispatch.reply.active = Some(self.viewer_dispatches.activate(&dispatch.viewer, self.program.clone()));
        }
        message
    }

    /// The viewer's dispatch running `to`'s message on this thread waits on a call: the mailbox goes on without it, on
    /// another scheduler thread, when it holds a message that can run now.
    fn lend_turn(self: &Arc<Self>, to: Option<usize>) {
        let runner = self.runner.upgrade();
        let start = {
            let mut held = self.mailbox(to).queue.lock();
            if self.runnable_at(to, &held.0, runner.as_ref()).is_some() {
                true
            } else {
                held.1 = false;
                false
            }
        };
        if start {
            self.start(to);
        }
    }

    /// Run up to `budget` of `to`'s messages, each the first that can run now ([`Self::runnable_at`]); answers whether
    /// one that can run is still waiting. A mailbox with none left is taken off the run queues until a send or a wake.
    fn drain_turn(&self, to: Option<usize>, budget: usize) -> TurnEnd {
        for _ in 0..budget.max(1) {
            let runner = self.runner.upgrade();
            let (next, postponed) = {
                let mut held = self.mailbox(to).queue.lock();
                let at = self.runnable_at(to, &held.0, runner.as_ref()).filter(|at| self.reserve_lane(to, &held.0[*at]));
                match at.and_then(|at| held.0.remove(at)) {
                    Some(message) => (Some(self.started(message)), false),
                    None => {
                        held.1 = false;
                        (None, !held.0.is_empty())
                    }
                }
            };
            let Some(next) = next else {
                self.note_postponed(to, postponed);
                return TurnEnd::Empty;
            };
            if self.run_taken(to, runner, next) {
                return TurnEnd::Empty;
            }
        }
        // A resume now at the front runs in this turn rather than behind the queue's other turns, at most
        // RUN_NEXT_STREAK of them; a controlled schedule decides every pick itself, so under one none does.
        let mut resumed = 0;
        loop {
            let runner = self.runner.upgrade();
            let next = {
                let mut held = self.mailbox(to).queue.lock();
                match self.runnable_at(to, &held.0, runner.as_ref()) {
                    Some(at) if resumed < super::scheduler::RUN_NEXT_STREAK && YieldedTurn::resumes(&held.0[at]) && self.resumes_in_turn() && self.reserve_lane(to, &held.0[at]) => held.0.remove(at).map(|message| self.started(message)),
                    Some(_) => return TurnEnd::More,
                    None => {
                        held.1 = false;
                        let postponed = !held.0.is_empty();
                        drop(held);
                        self.note_postponed(to, postponed);
                        return TurnEnd::Empty;
                    }
                }
            };
            let Some(next) = next else { return TurnEnd::More };
            resumed += 1;
            ParkCounts::note(&self.parks.run_in_turn);
            if self.run_taken(to, runner, next) {
                return TurnEnd::Empty;
            }
        }
    }

    /// Whether a resume may run in the turn that found it at its mailbox's front: not under a controlled schedule.
    fn resumes_in_turn(&self) -> bool {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let followed = self.program.upgrade().is_some_and(|program| program.followed_schedule().is_some());
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let followed = true;
        !followed
    }

    /// Run `next`, just taken from `to`'s mailbox (its lane reserved when it takes it); answers whether it gave its
    /// mailbox up while it waited on a call, so another thread runs the mailbox now.
    fn run_taken(&self, to: Option<usize>, runner: Option<Arc<dyn OwnerRunner>>, next: OwnerMessage) -> bool {
        let _reserved = to.and_then(|_| self.kernel(to)).map(Unreserve);
        let (Some(kernel), Some(runner)) = (self.kernel(to), runner) else { return false };
        super::scheduler::note_message();
        let point = next.point();
        let parkable = matches!(&next, OwnerMessage::Dispatch(_) | OwnerMessage::Deliver(..) | OwnerMessage::Tick { .. } | OwnerMessage::Continue(_) | OwnerMessage::Call(..) | OwnerMessage::DueTick { .. } | OwnerMessage::Completion(_));
        // The rest of a row kernel turn that parked holding its own row steps that row as its own again (P-058 L6).
        let _turn_row = TurnRow::enter(match &next {
            OwnerMessage::Continue(turn) => turn.session_turn.as_ref().and_then(SessionCallTurn::held_row),
            OwnerMessage::Completion(completion) if to.is_some_and(|index| index >= self.sessions) => Some((completion.site.trait_name.clone(), completion.site.entity_id.clone())),
            OwnerMessage::Dispatch(message) if to.is_some_and(|index| index >= self.sessions) => message.dispatch.target.clone(),
            _ => None,
        });
        let due = self.due_ticks.of(to, &next);
        let kind = match &next {
            OwnerMessage::Completion(_) => MessageKind::Completion,
            OwnerMessage::Continue(turn) if turn.completion => MessageKind::Completion,
            OwnerMessage::TickPass(..) => MessageKind::TickPass,
            _ if due.is_some() => MessageKind::TickPass,
            _ => MessageKind::Other,
        };
        let outer_rest = DUE_REST.with(|held| held.replace(None));
        let in_turn = InMailboxTurn::enter(MailboxTurn { pool: self as *const Self as usize, to, parkable, lent: false, kind });
        // A message that panics is dropped, a call's caller answered with the crash, and the mailbox goes on (R3).
        if let Err(cause) = contained(|| Self::run_message(&kernel, &*runner, next, self)) {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), message = %point, cause = %cause, "crashed: an owner's message panicked; it is dropped and the mailbox goes on");
        }
        self.due_ticks.ended(due, DUE_REST.with(|held| held.replace(outer_rest)));
        // An owner's turn kept for a park its runner never made (a crash between them) is given back with the message.
        if let Some(unclaimed) = take_parked_session_turn() {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), message = %point, hold = %unclaimed.hold, "owner: a turn parked on a call was not kept; its owner's turn is given back");
            drop(unclaimed);
        }
        let lent = InMailboxTurn::lent();
        drop(in_turn);
        lent
    }

    /// A scheduler's mailbox went idle holding messages while its lane is not free: recorded in the schedule its kernel
    /// follows.
    fn note_postponed(&self, to: Option<usize>, postponed: bool) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some(kernel) = self.kernel(to).filter(|kernel| postponed && to.is_some() && !kernel.lane.free()) {
            kernel.schedule_note("mailbox-postponed");
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let _ = (to, postponed);
    }

    /// Run one message `kernel`'s mailbox handed it.
    fn run_message(kernel: &Arc<RuntimeKernel>, runner: &dyn OwnerRunner, next: OwnerMessage, pool: &OwnerPool) {
        // A tick pass runs as the timer's thread ran it: not detached, not in place (P5-2).
        let next = match next {
            OwnerMessage::TickPass(pass, ticket) => {
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                kernel.schedule_note("message:tick-pass");
                pass();
                drop(ticket);
                return;
            }
            // A due tick runs as the pass ran it, not detached and not in place, in bounded turns that park on a call it
            // must wait for (P-058 L4).
            OwnerMessage::DueTick { trait_name, tick } => {
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                kernel.schedule_note(&format!("message:due-tick:{trait_name}:{tick}"));
                let _turn = super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN);
                let event = orbital_core_base::bus_event::tick_event_key(&tick);
                match kernel.start_dispatch_tick(&trait_name, None, &tick) {
                    Ok(progress) => runner.run_owned(kernel, (&trait_name, "", &event), progress),
                    Err(error) => tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, error = %error, "a due tick could not start"),
                }
                return;
            }
            // A viewer's dispatch runs as the host's request thread ran it, in the viewer's own thread state: not in place,
            // its own detachment, bounded turns (P5-3).
            OwnerMessage::Dispatch(message) => {
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                kernel.schedule_note("message:dispatch");
                ParkCounts::note(&pool.parks.viewer_dispatches);
                let began = super::lane::clock_ns();
                pool.viewer_dispatches.times.queue.since(message.reply.sent_ns);
                let _turn = super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN);
                let super::viewer_dispatch::ViewerMessage { dispatch, thread, reply, .. } = *message;
                let _row = RowDispatch::enter(kernel.owner_index.filter(|index| *index >= pool.sessions).and(dispatch.target.clone()));
                runner.run_viewer_dispatch(kernel, dispatch, thread, reply);
                pool.viewer_dispatches.times.run.since(began);
                return;
            }
            OwnerMessage::Continue(mut turn) if turn.viewer => {
                let began = super::lane::clock_ns();
                if let Some(resume) = turn.resume.take() {
                    pool.parks.resumed(&resume);
                    let answered = RuntimeKernel::parked_reply_ready(&turn.continuation);
                    if !answered {
                        ParkCounts::note(&pool.parks.not_ready);
                    }
                }
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                if kernel.followed_schedule().is_some() {
                    kernel.schedule_note(&format!("message:continue:{}", turn.what));
                }
                if turn.abandoned || turn.session_ended(kernel) {
                    tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of a viewer's dispatch for an ended session dropped");
                    kernel.end_abandoned(*turn);
                    return;
                }
                if let Err(error) = turn.take_lane_again(kernel) {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, error = %error, "owner message: a dispatch parked on a call could not take its lane again; it is dropped");
                    return;
                }
                let _turn = super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN);
                runner.continue_turn(kernel, *turn);
                pool.viewer_dispatches.times.run.since(began);
                return;
            }
            other => other,
        };
        {
            // A message that parks reaches other owners as a dispatch there does: it calls them (P-058 slice 2, L6); an end
            // steps what it reaches in place.
            let _in_message = matches!(next, OwnerMessage::EndSession { .. }).then(StepsInPlace::message);
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            kernel.schedule_note(&next.point());
            // A completion sets its own scope from who asked; every other message is nobody's answer.
            let _detached = (!matches!(next, OwnerMessage::Completion(_))).then(DetachedScope::enter);
            // A cascade a message starts or continues yields at a unit boundary once its turn's budget is spent (P5-1b), and
            // parks on a call it must wait for (P-058 L1), a called unit and a host's answer's route too (P-058 L2, L3).
            let _turn = matches!(next, OwnerMessage::Deliver(..) | OwnerMessage::Tick { .. } | OwnerMessage::Continue(_) | OwnerMessage::Call(..) | OwnerMessage::Completion(_)).then(|| super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN));
            let started = match next {
                OwnerMessage::Continue(mut turn) => {
                    let parked = turn.resume.is_some() || turn.abandoned;
                    if let Some(resume) = turn.resume.take() {
                        pool.parks.resumed(&resume);
                        let answered = RuntimeKernel::parked_reply_ready(&turn.continuation);
                        if !answered {
                            ParkCounts::note(&pool.parks.not_ready);
                        }
                    }
                    // A host's answer's route runs whole whatever became of its session (P-058 L3).
                    let ended = !turn.completion && turn.session_ended(kernel);
                    if parked && (turn.abandoned || ended) {
                        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of a parked cascade for an ended session dropped");
                        kernel.end_abandoned(*turn);
                        return;
                    }
                    if ended {
                        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of a cascade for an ended session dropped");
                        return;
                    }
                    if let Err(error) = turn.take_lane_again(kernel) {
                        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, error = %error, "owner message: a cascade parked on a call could not take its lane again; it is dropped");
                        return;
                    }
                    runner.continue_turn(kernel, *turn);
                    return;
                }
                OwnerMessage::Completion(completion) => {
                    runner.run_completion(kernel, completion, true);
                    return;
                }
                OwnerMessage::Call(unit, call) => {
                    kernel.run_called_unit(*unit, call, runner);
                    return;
                }
                OwnerMessage::Deliver(items, _) => {
                    let first = items.front().map(|item| (item.trait_name.clone(), item.row.clone().unwrap_or_default(), item.event.clone())).unwrap_or_default();
                    (first, kernel.start_crossing(items))
                }
                OwnerMessage::Tick { trait_name, tick, session, rows } => {
                    // A message to a session that ended is dropped: its state went with it (EXEC-DIST-9).
                    if session.as_deref().is_some_and(|session| kernel.session_ended(session)) {
                        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, session = ?session, "owner message: tick for an ended session dropped");
                        return;
                    }
                    let first = (trait_name.clone(), rows.first().map(|r| r.1.clone()).unwrap_or_default(), orbital_core_base::bus_event::tick_event_key(&tick));
                    let _owner = session.as_deref().map(|session| kernel.enter_session(session));
                    let started = kernel.start_tick_rows(&trait_name, &tick, &rows);
                    (first, started)
                }
                OwnerMessage::TickPass(..) | OwnerMessage::Dispatch(_) | OwnerMessage::DueTick { .. } => return,
                OwnerMessage::EndSession { session, ended } => {
                    if !kernel.end_session_now(&session) {
                        kernel.send_end_session_with(&session, ended);
                    } else if let Some(ended) = ended {
                        let _ = ended.send(());
                    }
                    return;
                }
            };
            match started {
                ((trait_name, row, event), Ok(progress)) => runner.run_owned(kernel, (&trait_name, &row, &event), progress),
                ((trait_name, _, event), Err(error)) => tracing::error!(trait_name, event, error = %error, "an owner could not start a message it was sent"),
            }
        }
    }
}

impl RuntimeKernel {
    /// Hand program-wide rows to scheduler kernels from now on, their dispatches run by `runner` (EXEC-CONC-10). The
    /// schedulers are made the first time a row needs one.
    pub fn serve_owners(self: &Arc<Self>, runner: std::sync::Weak<dyn OwnerRunner>) {
        *self.owner_runner.write() = Some(runner);
        *self.self_ref.write() = Some(Arc::downgrade(self));
    }

    /// What each owner's turns have cost (EXEC-CONC-10): the program kernel's, each scheduler's and each scheduler's row
    /// turn, for the host's report.
    pub(crate) fn turn_stats(&self) -> Vec<(String, super::lane::TurnStats)> {
        let mut out = vec![("program".to_string(), self.lane.turn_stats())];
        if let Some(pool) = self.owners.get() {
            for (index, scheduler) in pool.schedulers.iter().enumerate() {
                out.push((format!("scheduler-{index}"), scheduler.lane.turn_stats()));
            }
            for (index, lane) in pool.row_lanes.iter().enumerate().skip(pool.sessions) {
                out.push((format!("rows-{index}"), lane.turn_stats()));
            }
        }
        out
    }

    /// Messages waiting across the owner pool's mailboxes, each mailbox locked in turn; 0 before a pool exists.
    pub(crate) fn waiting_messages(&self) -> usize {
        self.owners.get().map_or(0, |pool| {
            std::iter::once(&pool.program_mailbox).chain(pool.mailboxes.iter()).map(|mailbox| mailbox.queue.lock().0.len()).sum::<usize>()
        })
    }

    /// This kernel and each scheduler kernel of its owner pool.
    pub(crate) fn program_kernels(&self) -> Vec<&RuntimeKernel> {
        let mut kernels = vec![self];
        if let Some(pool) = self.owners.get() {
            kernels.extend(pool.schedulers.iter().map(|scheduler| scheduler.as_ref()));
        }
        kernels
    }

    /// The steps each owner kernel ran, by trait and event: (owner, trait, event, count, wall nanoseconds).
    pub(crate) fn step_costs(&self) -> Vec<(String, String, String, u64, u64)> {
        let mut kernels: Vec<(String, &RuntimeKernel)> = vec![("program".to_string(), self)];
        if let Some(pool) = self.owners.get() {
            for (index, scheduler) in pool.schedulers.iter().enumerate() {
                kernels.push((format!("scheduler-{index}"), scheduler.as_ref()));
            }
        }
        let mut out = Vec::new();
        for (owner, kernel) in kernels {
            for ((trait_name, event), (count, ns)) in kernel.step_costs.lock().iter() {
                out.push((owner.clone(), trait_name.clone(), event.clone(), *count, *ns));
            }
        }
        out.sort_by(|a, b| b.4.cmp(&a.4));
        out
    }

    /// Have the scheduler kernels this program's owners run on follow `schedule` (`kernel/schedule.rs`).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(super) fn schedulers_follow(&self, schedule: &Arc<super::schedule::Schedule>) {
        if let Some(pool) = self.owners.get() {
            for (index, scheduler) in pool.schedulers.iter().enumerate() {
                scheduler.follow_as_scheduler(schedule.clone(), index);
            }
        }
    }

    /// Hand `run`, a host's answer to a keyed ask, to `owner`'s mailbox, so it runs after the message that owner has in
    /// hand and in arrival order with its others. Answers `run` back when no owners are served: it runs where it is.
    pub(crate) fn mail_completion(&self, owner: &RuntimeKernel, run: OwnerCompletion) -> Result<(), OwnerCompletion> {
        match self.owner_pool() {
            Some(pool) => {
                pool.send(owner.owner_index, OwnerMessage::Completion(run));
                Ok(())
            }
            None => Err(run),
        }
    }

    /// The rest of a cascade this kernel's turn yielded runs as this owner's next turn, ahead of its other mail (P5-1b).
    /// Answered back when no owners are served: it goes on where it is.
    pub(crate) fn continue_owner_turn(&self, turn: YieldedTurn) -> Result<(), YieldedTurn> {
        let Some(pool) = self.owners.get() else { return Err(turn) };
        note_rest(&turn);
        pool.send_front(self.owner_index, Box::new(turn));
        Ok(())
    }

    /// The rest of store ask `frame`'s pass, which its turn yielded, runs as the frame's next turn (P5-1b).
    pub(crate) fn continue_frame_turn(&self, frame: &str, turn: YieldedTurn) -> Result<(), YieldedTurn> {
        let Some(pool) = self.owners.get() else { return Err(turn) };
        pool.send_frame_front(frame, Box::new(turn));
        Ok(())
    }

    /// The yielded cascades waiting for their owner's or frame's next turn.
    pub(crate) fn yielded_turn_count(&self) -> usize {
        self.owners.get().map_or(0, |pool| {
            let owners: usize = std::iter::once(&pool.program_mailbox)
                .chain(pool.mailboxes.iter())
                .map(|mailbox| mailbox.queue.lock().0.iter().filter(|message| matches!(message, OwnerMessage::Continue(_))).count())
                .sum();
            let frames: usize = pool.frames.lock().iter().map(|held| held.queue.iter().filter(|message| matches!(message, FrameMessage::Continue(_))).count()).sum();
            owners + frames
        })
    }

    /// Run the first pass of a store ask's driver as the first message of the ask's frame mailbox (EXEC-STORE-4), so every
    /// completion of the frame's asks runs after the pass has ended; the mailbox steps on the row kernel the frame's key
    /// chose. Answered back to run here when no owners are served (nothing completes concurrently), or, holding the
    /// frame's mailbox until it ends, when this thread holds a lane the frame's work may need and will not give it up
    /// while it waits for the reply: the frame's row kernel's, or the program's (a unit the frame's work steps outside
    /// the frame takes it), unless it is this kernel's own outermost turn, which the wait gives up.
    pub(crate) fn send_driver_pass(&self, pass: super::store_park::DriverPass) -> Result<(), (super::store_park::DriverPass, Option<FrameHold>)> {
        let Some(pool) = self.owner_pool() else { return Err((pass, None)) };
        let frame = pass.call.key().to_string();
        let keeps = [pool.kernel(Some(pool.frame_scheduler(&frame))), pool.program.upgrade()].into_iter().flatten().any(|kernel| match kernel.lane.holder_here() {
            None => false,
            Some(outermost) => !(outermost && std::ptr::eq(Arc::as_ptr(&kernel), self)),
        });
        if keeps {
            pool.lock_path.note(super::lane::LockPath::HeldLaneFallback);
            return Err((pass, Some(pool.hold_frame(&frame))));
        }
        pool.send_to_frame(&frame, FrameMessage::Pass(Box::new(pass)));
        Ok(())
    }

    /// The kernel store ask `frame`'s messages step on: the row kernel its key hashes to once a pool serves the program,
    /// else this one.
    pub fn owner_of_frame(self: &Arc<Self>, frame: &str) -> Arc<RuntimeKernel> {
        self.owner_pool().and_then(|pool| pool.kernel(Some(pool.frame_scheduler(frame)))).unwrap_or_else(|| Arc::clone(self))
    }

    /// The store ask frames with messages waiting or running in their own mailbox.
    pub(crate) fn frame_mailbox_count(&self) -> usize {
        self.owners.get().map_or(0, |pool| pool.frames.lock().len())
    }

    /// Hand `run`, a host's answer to a keyed ask a store driver's frame made, to that frame's mailbox (EXEC-STORE-4).
    /// Answers `run` back when no owners are served: it runs where it is.
    pub(crate) fn mail_store_frame(&self, frame: &str, run: OwnerCompletion) -> Result<(), OwnerCompletion> {
        match self.owner_pool() {
            Some(pool) => {
                pool.send_to_frame(frame, FrameMessage::Completion(run));
                Ok(())
            }
            None => Err(run),
        }
    }

    /// Whether an owner kernel has a message waiting or running (EXEC-CONC-10): a host that ends a program once it is
    /// idle counts this as work in flight, as it counts an open call.
    pub fn owner_work_in_flight(&self) -> bool {
        self.owners.get().is_some_and(|pool| pool.busy())
    }

    /// Send `session`'s end to its scheduler's mailbox (EXEC-DIST-9), past the bound: an end is never refused. `false`
    /// when no owners are served: it ends where it is.
    pub(crate) fn send_end_session(&self, session: &str) -> bool {
        self.send_end_session_with(session, None)
    }

    /// [`Self::send_end_session`], `ended` told once the end has run. A host's thread waiting on it asked for an end
    /// that waits for the session's parked dispatches, as one taken in the session's turn does: those are not dropped.
    pub(crate) fn send_end_session_with(&self, session: &str, ended: Option<std::sync::mpsc::SyncSender<()>>) -> bool {
        let Some(pool) = self.owner_pool() else { return false };
        // A dispatch of the session parked on a call is dropped now, as a message to an ended owner is (P5-4).
        if ended.is_none() {
            pool.abandon_parked_of(session);
        }
        if pool.runner.upgrade().is_none() {
            return false;
        }
        let to = Some(pool.session_scheduler(session));
        let start = {
            let mut held = pool.mailbox(to).queue.lock();
            held.0.push_back(OwnerMessage::EndSession { session: session.to_string(), ended });
            !std::mem::replace(&mut held.1, true)
        };
        if start {
            pool.start(to);
        }
        true
    }

    /// A host's thread asks for `session`'s end and waits for it (P-058 L8, owner 2026-12-01): a message to the session's
    /// scheduler's mailbox, behind any end already queued there, never an entry into its lane. `None` where
    /// [`Self::send_viewer_dispatch`] runs in place, or with no owners served: it ends here.
    pub(crate) fn send_end_session_waited(&self, session: &str) -> Option<std::sync::mpsc::Receiver<()>> {
        if self.owner_index.is_some()
            || super::scheduler::on_scheduler_thread()
            || InMailboxTurn::current()
            || StepsInPlace::current()
            || FrameWork::current()
            || self.on_seam()
            || self.lane.holder_here().is_some()
        {
            return None;
        }
        let pool = self.owner_pool()?;
        if pool.lane_held_here(Some(pool.session_scheduler(session))) {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.send_end_session_with(session, Some(tx)).then_some(rx)
    }

    /// The ends of `session` its scheduler's mailbox holds, in mailbox order: `true` for one a host's thread waits on.
    pub fn queued_session_ends(&self, session: &str) -> Vec<bool> {
        let Some(pool) = self.owners.get() else { return Vec::new() };
        let held = pool.mailbox(Some(pool.session_scheduler(session))).queue.lock();
        held.0
            .iter()
            .filter_map(|message| match message {
                OwnerMessage::EndSession { session: queued, ended } if queued == session => Some(ended.is_some()),
                _ => None,
            })
            .collect()
    }

    /// A host's tick timer fired (P-058 P5-2): its `pass` is sent to the program's mailbox and run by a scheduler thread,
    /// so the timer's thread runs no kernel code. A pass still queued or running is not queued again, so a slow pass
    /// never piles passes up. With no owners served the pass runs here, as the timer ran it before.
    pub fn send_tick_pass(&self, pass: &TickPassFn) -> TickPassSent {
        let Some(pool) = self.owner_pool() else {
            pass();
            return TickPassSent::RanHere;
        };
        if pool.tick_pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return TickPassSent::Coalesced;
        }
        pool.send(None, OwnerMessage::TickPass(Arc::clone(pass), TickPassTicket(Arc::downgrade(&pool))));
        TickPassSent::Sent
    }

    /// A tick pass found `tick` of `trait_name` due (P-058 L4): it is sent to the program's mailbox as a message of its
    /// own, in the order the pass found it, and fires there in the program session. A tick whose last firing is still
    /// queued or running is not sent again, and one a full mailbox refuses is dropped and counted; neither waits. With
    /// no owners served the host fires it where it is.
    pub fn send_due_tick(&self, trait_name: &str, tick: &str) -> DueTickSent {
        let Some(pool) = self.owner_pool() else { return DueTickSent::Unserved };
        let key = (trait_name.to_string(), tick.to_string());
        if !pool.due_ticks.book.lock().open.insert(key.clone()) {
            pool.due_ticks.coalesced.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return DueTickSent::Coalesced;
        }
        let start = {
            let mut held = pool.program_mailbox.queue.lock();
            if held.0.len() >= MAILBOX_BOUND {
                None
            } else {
                held.0.push_back(OwnerMessage::DueTick { trait_name: key.0.clone(), tick: key.1.clone() });
                Some(!std::mem::replace(&mut held.1, true))
            }
        };
        match start {
            None => {
                pool.due_ticks.book.lock().open.remove(&key);
                pool.due_ticks.refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, tick, bound = MAILBOX_BOUND, "the program's mailbox is full: a due tick is dropped");
                DueTickSent::Refused
            }
            Some(start) => {
                if start {
                    pool.start(None);
                }
                DueTickSent::Sent
            }
        }
    }

    /// The due ticks sent and not yet ended, and the firings coalesced or refused (P-058 L4).
    pub(crate) fn due_tick_tables(&self) -> Vec<(&'static str, usize)> {
        self.owners.get().map_or_else(|| DueTicks::default().tables(), |pool| pool.due_ticks.tables())
    }

    /// Take this kernel's lane for a dispatch entry. On a session kernel, an outermost entry of a session one of whose
    /// dispatches waits on a call waits first for that call to end (owner 2026-11-30, Q1), outside the lane, so other
    /// sessions on the kernel run meanwhile.
    pub(crate) fn enter_lane(&self, turn: Option<super::lane::LaneTurn>) -> Result<super::lane::LaneGuard, KernelError> {
        let session = self.thread_session();
        self.enter_lane_for(turn, session.as_deref())
    }

    pub(crate) fn enter_lane_for(&self, turn: Option<super::lane::LaneTurn>, session: Option<&str>) -> Result<super::lane::LaneGuard, KernelError> {
        let (None, Some(session), Some(_), Some(pool)) = (turn, session, self.owner_index, self.owners.get()) else {
            return self.lane.enter(turn);
        };
        loop {
            pool.wait_session_free(session);
            let guard = self.lane.enter(None)?;
            if !guard.is_outermost() || !pool.session_waits(session) {
                return Ok(guard);
            }
            drop(guard);
        }
    }

    /// `session`'s turn, kept while its dispatch on this session kernel waits on a call with the kernel's lane given up.
    pub(crate) fn keep_session_turn(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let kept = self.hold_session_turn(session)?;
        self.lend_mailbox_turn();
        Some(kept)
    }

    /// [`Self::keep_session_turn`] for a dispatch that parks on its call (P5-4): its turn ends, so the mailbox goes on
    /// with no lending.
    pub(crate) fn hold_session_turn(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let (Some(session), Some(_), Some(pool)) = (session, self.owner_index, self.owners.get()) else { return None };
        *pool.session_calls.lock().waiting.entry(session.to_string()).or_insert(0) += 1;
        Some(SessionCallTurn { pool: Arc::clone(pool), hold: Hold::Session(session.to_string()), to: self.owner_index, instance: None })
    }

    /// The owner a turn of this kernel's mailbox that parks on a call holds until its rest runs (P-058 L1): its session on
    /// a session kernel (none without one), else this row kernel or the program.
    pub(crate) fn hold_parked_owner(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let pool = self.owners.get()?;
        // A store frame's message holds its frame, not the kernel it steps on nor its asker's session (P-058 L5).
        if MAILBOX_TURN.with(std::cell::Cell::get).is_some_and(|turn| turn.kind == MessageKind::Frame && turn.to == self.owner_index) {
            return None;
        }
        // A row kernel's turn that knows its own row holds that instance only (P-058 L6).
        let own_row = self.owner_index.filter(|index| *index >= pool.sessions).and_then(|_| RouteSite::current().or_else(TurnRow::current));
        let hold = match (self.owner_index, own_row) {
            (Some(index), _) if index < pool.sessions => return self.hold_session_turn(session),
            (Some(index), Some((trait_name, row))) => {
                pool.session_calls.lock().rows.push((index, trait_name.clone(), row.clone()));
                return Some(SessionCallTurn { pool: Arc::clone(pool), hold: Hold::Instance(index, trait_name, row), to: self.owner_index, instance: None });
            }
            (Some(index), None) => Hold::Row(index),
            (None, _) => Hold::Program,
        };
        *pool.session_calls.lock().owners.entry(hold.owner()).or_insert(0) += 1;
        Some(SessionCallTurn { pool: Arc::clone(pool), hold, to: self.owner_index, instance: None })
    }

    /// [`Self::hold_parked_owner`] for a turn that parks, and, for a called unit's (`instance`), that unit's own instance
    /// besides (P-058 L2): a call to it waits too, so its replay steps the state it suspended on. `waits_on` is the store
    /// call it parks on.
    pub(crate) fn hold_parked_turn(&self, session: Option<&str>, instance: Option<(String, String)>, waits_on: Option<&str>) -> Option<SessionCallTurn> {
        let mut held = self.hold_parked_owner(session)?;
        // A route parked on a call to another owner is between its units: only one parked inside a step, on its store
        // read, holds its instance from calls too (P-058 L6, cycle 3).
        let strict = match instance {
            Some(instance) => Some(instance),
            None => RouteSite::current().filter(|_| waits_on.is_some()),
        };
        if let (Some((trait_name, row)), Hold::Program | Hold::Row(_) | Hold::Instance(..)) = (strict, &held.hold) {
            held.pool.session_calls.lock().instances.push(HeldInstance { to: self.owner_index, trait_name: trait_name.clone(), row: row.clone(), waits_on: waits_on.map(str::to_string) });
            held.instance = Some((trait_name, row));
        }
        Some(held)
    }

    /// Whether a dispatch on this kernel that must wait on a store call parks instead (P5-4, P-058 L1): it runs as a
    /// message of this kernel's own mailbox driven through its runner's turn (a viewer's dispatch, a delivery, a tick, a
    /// called unit or the rest of one), in that message's turn armed to park, outside any unit or host answer. A dispatch
    /// nested in place, a completion, a store frame's work and a dispatch a host's thread drives wait in place.
    pub(crate) fn parks_here(&self) -> bool {
        let Some(pool) = self.owners.get() else { return false };
        super::scheduler::turn_parks()
            && MAILBOX_TURN.with(std::cell::Cell::get).is_some_and(|turn| turn.parkable && !turn.lent && turn.to == self.owner_index && turn.pool == Arc::as_ptr(pool) as usize)
    }

    /// Park `turn`, whose dispatch waits on a store call, until that call's reply lands (P5-4): it keeps the session turn
    /// its drive handed over on this thread, and its rest goes to the front of this kernel's mailbox. Answered back,
    /// holding its lane again, when this kernel has no mailbox to come back to.
    pub(crate) fn park_turn(&self, mut turn: YieldedTurn) -> Result<(), YieldedTurn> {
        turn.session_turn = take_parked_session_turn();
        // A run whose children are all parked waits on all of their replies with one wake (P-058 L7).
        let children = RuntimeKernel::child_waits(&turn.continuation);
        if let (Some(pool), false) = (self.owners.get(), children.is_empty()) {
            let on_owner = children.iter().any(|wait| matches!(wait, ChildWait::Owner(_)));
            ParkCounts::note(if on_owner { &pool.parks.on_owner_calls } else { &pool.parks.on_store_calls });
            pool.log_park(format!("children:{}", children.len()));
            note_rest(&turn);
            pool.park_until(self.owner_index, None, turn, |wake| RuntimeKernel::when_a_child_ready(&children, wake));
            return Ok(());
        }
        let call = turn.continuation.parked_on_call().cloned();
        let owner_call = turn.continuation.parked_on_owner_call().cloned();
        match (self.owners.get(), call, owner_call) {
            (Some(pool), Some(call), _) => {
                ParkCounts::note(&pool.parks.on_store_calls);
                pool.log_park(format!("store:{}", call.key()));
                note_rest(&turn);
                pool.park(self.owner_index, turn, &call);
                Ok(())
            }
            (Some(pool), None, Some(slot)) => {
                ParkCounts::note(&pool.parks.on_owner_calls);
                pool.log_park(slot.what().to_string());
                note_rest(&turn);
                pool.park_on_owner_call(self.owner_index, turn, &slot);
                Ok(())
            }
            _ => {
                if let Err(error) = turn.take_lane_again(self) {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, error = %error, "owner: a dispatch that could not park could not take its lane again");
                }
                Err(turn)
            }
        }
    }

    /// Park `turn`, a message of store ask `frame` that waits on a store call or on a call to another owner (P-058 L5),
    /// until that call's reply lands: its rest goes to the front of the frame's mailbox, which runs nothing else meanwhile.
    /// Answered back as [`Self::park_turn`] does when it waits on neither.
    pub(crate) fn park_frame_turn(&self, frame: &str, mut turn: YieldedTurn) -> Result<(), YieldedTurn> {
        let Some(pool) = self.owners.get() else { return self.park_turn(turn) };
        let children = RuntimeKernel::child_waits(&turn.continuation);
        if !children.is_empty() {
            turn.session_turn = take_parked_session_turn();
            pool.log_park(format!("frame:{frame}:children:{}", children.len()));
            pool.park_frame(frame, self.owner_index, turn, |wake| RuntimeKernel::when_a_child_ready(&children, wake));
            return Ok(());
        }
        if let Some(call) = turn.continuation.parked_on_call().cloned() {
            turn.session_turn = take_parked_session_turn();
            ParkCounts::note(&pool.parks.on_store_calls);
            pool.log_park(format!("frame:{frame}:store:{}", call.key()));
            pool.park_frame(frame, self.owner_index, turn, |wake| call.when_ready(wake));
            return Ok(());
        }
        if let Some(slot) = turn.continuation.parked_on_owner_call().cloned() {
            turn.session_turn = take_parked_session_turn();
            ParkCounts::note(&pool.parks.on_owner_calls);
            pool.log_park(format!("frame:{frame}:{}", slot.what()));
            pool.park_frame(frame, self.owner_index, turn, |wake| slot.when_ready(wake));
            return Ok(());
        }
        self.park_turn(turn)
    }

    /// The rest of a dispatch dropped while parked (its session ended): its waiter is answered with the error now, and the
    /// frame of each store call it had open ends once that call has its reply, as the dispatch would have ended it; a
    /// call whose driver ran nested in the dispatch ends with it.
    pub(crate) fn end_abandoned(&self, mut turn: YieldedTurn) {
        let held: Box<dyn std::any::Any + Send> = Box::new(());
        drop(std::mem::replace(&mut turn.held, held));
        drop(turn.session_turn.take());
        turn.abandoned = true;
        let mut waiting = None;
        for (call, in_place) in turn.continuation.open_store_calls() {
            if in_place && !call.ready() {
                self.store_calls.land(call.key(), &crate::resumable::DispatchOutcomes::default());
            }
            if call.ready() {
                self.end_store_frame(call.key());
            } else if waiting.is_none() {
                waiting = Some(call);
            }
        }
        match (waiting, self.owners.get()) {
            (Some(call), Some(pool)) => pool.park(self.owner_index, turn, &call),
            _ => drop(turn),
        }
    }

    /// The dispatches parked on calls, abandoned ones waiting to end their calls' frames included.
    pub(crate) fn parked_call_count(&self) -> usize {
        self.owners.get().map_or(0, |pool| pool.parked.lock().turns.len())
    }

    /// The latest parks, numbered from the pool's first: `<trait>:<event>` of a call to another owner, `store:<key>` of a
    /// store call.
    pub fn recent_parks(&self) -> Vec<(u64, String)> {
        self.owners.get().map_or_else(Vec::new, |pool| pool.park_log.lock().1.iter().cloned().collect())
    }

    /// `<trait>:<event>` of the unit each dispatch parked on a call to another owner now waits on, in park order.
    pub fn parked_owner_call_units(&self) -> Vec<String> {
        self.owners.get().map_or_else(Vec::new, |pool| {
            let parked = pool.parked.lock();
            let mut units: Vec<(u64, String)> = parked.turns.iter().filter_map(|(id, _, turn)| turn.continuation.parked_on_owner_call().map(|slot| (*id, slot.what().to_string()))).collect();
            units.sort();
            units.into_iter().map(|(_, what)| what).collect()
        })
    }

    /// The dispatches parked on a call to another owner, abandoned ones waiting for the reply included.
    pub(crate) fn parked_owner_call_count(&self) -> usize {
        self.owners.get().map_or(0, |pool| pool.parked.lock().turns.iter().filter(|(_, _, turn)| turn.continuation.parked_on_owner_call().is_some()).count())
    }

    /// The dispatches parked on a call to another owner that only the thread landing the call's reply resumes: the wake
    /// is registered on the call and the mailbox it resumes in runs no turn (a running one takes the resume itself).
    pub fn parked_owner_calls_awaiting_reply(&self) -> usize {
        self.owners.get().map_or(0, |pool| {
            let waiting: Vec<Option<usize>> = pool.parked.lock().turns.iter().filter(|(_, _, turn)| turn.continuation.parked_on_owner_call().is_some_and(|slot| slot.awaits_wake())).map(|(_, to, _)| *to).collect();
            waiting.into_iter().filter(|to| !pool.mailbox(*to).queue.lock().1).count()
        })
    }

    /// A viewer's dispatch run as this session kernel's message gives the kernel's mailbox up while it waits on a call,
    /// as it gives the kernel's lane up (owner 2026-11-30, Q1): the mailbox goes on with other sessions' messages on
    /// another scheduler thread, and this thread finishes the dispatch after the reply.
    fn lend_mailbox_turn(&self) {
        let (Some(pool), Some(index)) = (self.owners.get(), self.owner_index) else { return };
        let Some(mut turn) = MAILBOX_TURN.with(std::cell::Cell::get) else { return };
        if !turn.parkable || turn.lent || turn.kind == MessageKind::Frame || turn.to != Some(index) || turn.pool != Arc::as_ptr(pool) as usize {
            return;
        }
        turn.lent = true;
        MAILBOX_TURN.with(|held| held.set(Some(turn)));
        pool.lend_turn(Some(index));
    }

    /// A viewer's dispatch begun off the scheduler threads (P-058 P5-3, owner 2026-11-30 night, R1): sent to the mailbox
    /// of the session kernel the viewer's dispatches run on, and run there by a scheduler thread in the viewer's session,
    /// asker and detachment and in the host's per-thread state; the caller waits on the reply. Answered back to run where
    /// it is on a kernel no host serves owners for, on a scheduler thread or inside any owner's message, inside a store
    /// frame's work or a store driver's run, for a thread with no viewer, and for one that holds a lane (a dispatch
    /// nested in place).
    pub fn send_viewer_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        self.send_viewer_dispatch_in(dispatch, false)
    }

    fn send_viewer_dispatch_in(&self, mut dispatch: super::viewer_dispatch::ViewerDispatch, opener_turn: bool) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        if self.runs_where_it_is(opener_turn) {
            return Err(dispatch);
        }
        let (session, asker) = (self.thread_session(), self.thread_asker());
        let Some(viewer) = session.clone().or_else(|| asker.clone()) else { return Err(dispatch) };
        let Some(pool) = self.owner_pool() else { return Err(dispatch) };
        let to = pool.session_scheduler(&viewer);
        if pool.lane_held_here(Some(to)) {
            return Err(dispatch);
        }
        let thread = super::viewer_dispatch::ViewerThread { session, asker, detached: DetachedScope::current(), host: dispatch.host.take(), identity: self.run_identity() };
        let (reply, waiting) = pool.viewer_dispatches.reply_to();
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, viewer = %viewer, to = %owner_label(Some(to)), "owner:viewer-dispatch");
        pool.send(Some(to), OwnerMessage::Dispatch(Box::new(super::viewer_dispatch::ViewerMessage { dispatch, thread, viewer: viewer.to_string(), reply })));
        Ok(waiting)
    }

    /// A dispatch a host's thread begins on the program's own state with no viewer (P-058 L8): an inbound delivery, a
    /// program-session dispatch, a mount the host runs for itself. Sent to the program's mailbox and run there by a
    /// scheduler thread in the program session and the host's per-thread state, so its crossings into keyed rows are
    /// calls that park; the caller waits on the reply. Program dispatches start in the order they arrive in the mailbox,
    /// one at a time: the next waits while one runs or is parked. Answered back to run where it is where
    /// [`Self::send_viewer_dispatch`] answers back, and for a thread with a viewer, whose dispatch is that one's.
    pub fn send_program_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        self.send_program_dispatch_in(dispatch, false)
    }

    fn send_program_dispatch_in(&self, mut dispatch: super::viewer_dispatch::ViewerDispatch, opener_turn: bool) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        if self.runs_where_it_is(opener_turn) || self.thread_session().is_some() || self.thread_asker().is_some() {
            return Err(dispatch);
        }
        let Some(pool) = self.owner_pool() else { return Err(dispatch) };
        if pool.schedulers.iter().any(|kernel| kernel.lane.holder_here().is_some()) {
            return Err(dispatch);
        }
        let thread = super::viewer_dispatch::ViewerThread { session: None, asker: None, detached: DetachedScope::current(), host: dispatch.host.take(), identity: self.run_identity() };
        // A dispatch addressed to a keyed row is that row's (P-058 L8b): its owner's message, ordered per instance, never
        // the program's.
        let row = dispatch.target.take().filter(|(trait_name, row)| row != crate::process_result::RUNTIME_SINGLETON && self.scheduled_rows(trait_name));
        let (to, viewer) = match &row {
            Some((trait_name, row)) => (Some(pool.scheduler_of(trait_name, row)), format!("row {trait_name}#{row}")),
            None => (None, PROGRAM_DISPATCHES.to_string()),
        };
        dispatch.target = row;
        let (reply, waiting) = pool.viewer_dispatches.reply_to();
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, to = %owner_label(to), "owner:program-dispatch");
        pool.send(to, OwnerMessage::Dispatch(Box::new(super::viewer_dispatch::ViewerMessage { dispatch, thread, viewer, reply })));
        Ok(waiting)
    }

    /// A dispatch or mount a guest's host begins on this, the guest's, program (P-058): sent as
    /// [`Self::send_viewer_dispatch`] sends it, else as [`Self::send_program_dispatch`], with "inside a run" judged by this
    /// program's owners alone. A thread running another program's owner's turn (the guest's opener's) that holds none of
    /// this program's lanes sends it and waits, the wait compensated. A guest that `calls_back` into its opener (opened
    /// with `program: true`) runs where it is from such a turn instead, counted as a held-lane fallback: the opener's turn
    /// would wait holding the owners the guest's call back needs.
    pub fn send_guest_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch, calls_back: bool) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        let Some(opener_turn) = self.guest_opener_turn(calls_back) else { return Err(dispatch) };
        self.send_viewer_dispatch_in(dispatch, opener_turn).or_else(|dispatch| self.send_program_dispatch_in(dispatch, opener_turn))
    }

    /// [`Self::send_guest_dispatch`] for a start that never looks for its viewer's owner (a guest's isolated step): only
    /// ever the program's mailbox's message, else run where it is.
    pub fn send_guest_program_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch, calls_back: bool) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        let Some(opener_turn) = self.guest_opener_turn(calls_back) else { return Err(dispatch) };
        self.send_program_dispatch_in(dispatch, opener_turn)
    }

    /// Whether this thread runs another program's owner's turn; `None` when a guest that calls back must run here.
    fn guest_opener_turn(&self, calls_back: bool) -> Option<bool> {
        let pool = self.owner_pool();
        let opener_turn = MAILBOX_TURN.with(std::cell::Cell::get).is_some_and(|turn| pool.as_ref().is_none_or(|pool| turn.pool != Arc::as_ptr(pool) as usize));
        if opener_turn && calls_back {
            self.note_guest_in_place();
            return None;
        }
        Some(opener_turn)
    }

    /// A guest's dispatch its host runs where it is, on a thread its opener's dispatch runs on (P-058): counted as one of
    /// this program's held-lane fallbacks.
    pub fn note_guest_in_place(&self) {
        if let Some(pool) = self.owner_pool() {
            pool.lock_path.note(super::lane::LockPath::HeldLaneFallback);
        }
    }

    /// Whether a dispatch begun on this thread runs where it is: on an owner kernel, on the store seam, holding this
    /// kernel's lane, or, judged by `opener_turn`, inside a run. A thread running another program's owner's turn is inside
    /// this program's run only when it holds one of this pool's lanes; any other thread is inside one on a scheduler
    /// thread, in an owner's message, a store frame's work or what steps in place.
    fn runs_where_it_is(&self, opener_turn: bool) -> bool {
        if self.owner_index.is_some() || self.on_seam() || self.lane.holder_here().is_some() {
            return true;
        }
        if opener_turn {
            return self.owners.get().is_some_and(|pool| pool.lane_here());
        }
        super::scheduler::on_scheduler_thread() || InMailboxTurn::current() || StepsInPlace::current() || FrameWork::current()
    }

    /// Whether a host serves owners for this program (EXEC-CONC-10).
    pub(crate) fn serves_owners(&self) -> bool {
        self.owner_pool().is_some()
    }

    /// The row kernel a dispatch of `trait_name` on `row` starts on when this thread runs it as that row's own message
    /// (P-058 L8b).
    pub(crate) fn row_dispatch_owner(&self, trait_name: &str, row: Option<&str>) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index.is_some() {
            return None;
        }
        let (row, pool) = (row?, self.owners.get()?);
        RowDispatch::claim(trait_name, row).then(|| Arc::clone(&pool.schedulers[pool.scheduler_of(trait_name, row)]))
    }

    /// Viewers' dispatches sent and not answered, those still waiting in a mailbox, and the viewers with one running.
    pub(crate) fn viewer_dispatch_counts(&self) -> (usize, usize, usize) {
        self.owners.get().map_or((0, 0, 0), |pool| {
            let queued = pool
                .mailboxes
                .iter()
                .map(|mailbox| mailbox.queue.lock().0.iter().filter(|message| matches!(message, OwnerMessage::Dispatch(_))).count())
                .sum();
            (pool.viewer_dispatches.open(), queued, pool.viewer_dispatches.active_count())
        })
    }

    /// Whether a dispatch of `session` waits on a call: that session's completions and ticks wait in its mailbox.
    pub(crate) fn session_waits_on_call(&self, session: &str) -> bool {
        self.owners.get().is_some_and(|pool| pool.session_waits(session))
    }

    /// The sessions waiting on a call, and the dispatches waiting for such a session's turn.
    pub(crate) fn session_call_counts(&self) -> (usize, usize) {
        self.owners.get().map_or((0, 0), |pool| {
            let calls = pool.session_calls.lock();
            (calls.waiting.len(), calls.blocked)
        })
    }

    /// A dispatch that deferred keys has ended: its owners' postponed completions may run now.
    pub(crate) fn wake_postponed(&self) {
        if let Some(pool) = self.owners.get() {
            pool.wake();
        }
    }

    fn owner_pool(&self) -> Option<Arc<OwnerPool>> {
        if let Some(pool) = self.owners.get() {
            return Some(Arc::clone(pool));
        }
        if self.owner_index.is_some() {
            return None;
        }
        let runner = self.owner_runner.read().clone()?;
        let program = self.self_ref.read().clone()?;
        let sessions = scheduler_count();
        let count = 2 * sessions;
        let schedulers = (0..count)
            .map(|index| Arc::new(Self::assemble(self.effect_executor.environment(), Arc::clone(&self.entity_source), self.config.clone(), Some(self), Some(index))))
            .collect();
        let pool = Arc::new(OwnerPool { schedulers, sessions, row_lanes: (0..count).map(|_| Arc::default()).collect(), mailboxes: (0..count).map(|_| Mailbox::default()).collect(), program_mailbox: Mailbox::default(), frames: Default::default(), program, runner, session_calls: Default::default(), session_free: Default::default(), calls: Default::default(), id: NEXT_POOL.fetch_add(1, std::sync::atomic::Ordering::Relaxed), tick_pending: std::sync::atomic::AtomicBool::new(false), due_ticks: Default::default(), viewer_dispatches: Default::default(), parked: Default::default(), lock_path: Default::default(), parks: Default::default(), park_log: Default::default() });
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, schedulers = count, "program-wide rows run on owner kernels (EXEC-CONC-10)");
        self.lane.count_lock_path(Arc::clone(&pool.lock_path));
        // A scheduler's messages, and a row kernel's frames', wait in their mailboxes for its lane to be free (EXEC-DIST-9,
        // P-058 slice 1): its release wakes them.
        for (index, scheduler) in pool.schedulers.iter().enumerate() {
            scheduler.lane.count_lock_path(Arc::clone(&pool.lock_path));
            let woken = Arc::downgrade(&pool);
            let rows = index >= pool.sessions;
            scheduler.lane.on_free(Box::new(move || {
                if let Some(pool) = woken.upgrade() {
                    pool.wake_mailbox(Some(index));
                    if rows {
                        pool.wake_frames_on(index);
                    }
                }
            }));
        }
        let woken = Arc::downgrade(&pool);
        self.keyed_parks.on_settled(Box::new(move || {
            if let Some(pool) = woken.upgrade() {
                pool.wake();
            }
        }));
        let _ = self.owners.set(Arc::clone(&pool));
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some(schedule) = self.followed_schedule() {
            self.schedulers_follow(&schedule);
        }
        Some(Arc::clone(self.owners.get()?))
    }

    /// Whether someone waits on the cascade this thread runs, so a delivery to another owner in it steps here under that
    /// owner's turn instead of being sent: everything but detached work (an owner's message, a completion no viewer and
    /// no awaiting dispatch asked for), whose cascade nobody reads.
    pub(super) fn viewer_waits(&self) -> bool {
        !DetachedScope::current()
    }

    /// Whether `trait_name`'s rows are owners a scheduler runs: a keyed trait mounted on a server endpoint (`boot`,
    /// `http`, `stdio`), so one instance per row for the program's life.
    fn scheduled_rows(&self, trait_name: &str) -> bool {
        self.listener_manager.is_keyed(trait_name) && self.registry.server_endpoint_traits.read().contains(trait_name)
    }

    /// The owner of `trait_name`'s state on `row` as stepped by a unit `in_session` (a viewer's session, not the program
    /// session): a program-wide row's scheduler, the session's scheduler for a trait with one instance per session while
    /// the unit steps in a session, else the program's kernel (`None`).
    fn owner_of(&self, pool: &OwnerPool, trait_name: &str, row: Option<&str>, in_session: bool) -> Option<usize> {
        if let Some(row) = row.filter(|row| *row != crate::process_result::RUNTIME_SINGLETON && self.scheduled_rows(trait_name)) {
            return Some(pool.scheduler_of(trait_name, row));
        }
        if self.owner_class(trait_name) == OwnerClass::Session && self.owner_index.is_some() && in_session {
            return self.owner_index;
        }
        None
    }


    /// Where a delivery to `trait_name` on `row` steps (EXEC-CONC-10): sent to another owner when nobody waits on this
    /// cascade, called there from a viewer's outermost dispatch, refused from a viewer's dispatch nested in place, else
    /// here holding the turn its owner's state needs for the unit. Turns are taken in one order only: a viewer's
    /// scheduler lane or a store frame's row kernel lane (held for the whole dispatch or message), then the program's
    /// lane, then a row turn (held for one unit, never with another), so no two dispatches wait on each other.
    #[cfg(test)]
    pub(super) fn unit_owner(&self, trait_name: &str, row: Option<&str>) -> Result<UnitOwner, KernelError> {
        self.unit_owner_in(trait_name, row, false, self.thread_session().is_some())
    }

    /// Where a unit's delivery steps, for a unit of a drive that parks on a call it makes (`parks`): the program's and a row
    /// kernel's own mailbox turn then calls the owner of what it reaches too (P-058 L6). `in_session`: the unit steps in a
    /// viewer's session, as its run's context fixed it.
    pub(super) fn unit_owner_in(&self, trait_name: &str, row: Option<&str>, parks: bool, in_session: bool) -> Result<UnitOwner, KernelError> {
        let Some(pool) = self.owner_pool() else { return Ok(UnitOwner::Here(None)) };
        // A store ask's frame steps wherever its work runs (EXEC-STORE-4): its mailbox's worker, or the thread holding it.
        if row.is_some_and(|row| self.store_ask_frames.read().contains(row)) {
            return Ok(UnitOwner::Here(None));
        }
        // A frame's message on its row kernel is the program's own work: it reaches other owners as the program would.
        let frame_work = self.owner_index.is_some() && FrameWork::current();
        let here = if frame_work { None } else { self.owner_index };
        let owner = self.owner_of(&pool, trait_name, row, in_session);
        // A store frame's work that reaches the instance a called unit parked on that very store call holds would wait on
        // its own waiter, or step the state that unit replays (P-058 L2, cycle 4): refused, naming the store edge.
        if frame_work {
            if let Some(frame) = pool.instance_waits_on_this_frame(owner, trait_name, row.unwrap_or(crate::process_result::RUNTIME_SINGLETON)) {
                let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: format!("{} (a unit parked on store ask {frame} holds it)", owner_label(owner)), from: format!("store ask {frame}'s frame") };
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, "owner:nested-crossing-refused");
                return Err(KernelError::NestedCrossing(edge));
            }
            // P-058 L5: a frame's message calls the owner of the program's or another row's state its work reaches and
            // parks on the call, giving its lane up; only a frame's own rows step in its turn.
            if self.frame_turn_parks(&pool) {
                return Ok(UnitOwner::Call(pool, owner));
            }
        }
        if owner != here {
            if !self.viewer_waits() {
                return Ok(UnitOwner::Send(pool, owner));
            }
            // A thread that holds the callee's own lane (a dispatch it started under it) would wait on itself.
            let calls = self.calls_owners(&pool, owner, parks);
            if calls && !pool.lane_held_here(owner) {
                return Ok(UnitOwner::Call(pool, owner));
            }
            if self.nested_in_place(&pool) {
                let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: owner_label(owner), from: owner_label(self.owner_index) };
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, "owner:nested-crossing-refused");
                return Err(KernelError::NestedCrossing(edge));
            }
            // On a served kernel a dispatch nested in place, on this kernel's lane or under a dispatch holding the callee's
            // lane, never steps another owner's state: refused naming the edge (owner 2026-12-01, "Erlang's way").
            if calls || self.nested_here() {
                return Err(Self::refused_nested(trait_name, row, owner, self.owner_index, calls));
            }
            let why = self.foreign_step_reason(&pool, frame_work);
            tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, row = ?row, from = %owner_label(self.owner_index), to = %owner_label(owner), reason = why.table(), mailbox = InMailboxTurn::current(), "owner:foreign-step");
            pool.lock_path.note_foreign(why);
            return Ok(UnitOwner::Here(Some(pool.owner_turn(owner)?)));
        }
        if frame_work {
            if self.nested_here() {
                return Err(Self::refused_nested(trait_name, row, None, self.owner_index, false));
            }
            pool.lock_path.note_foreign(super::lane::ForeignStepReason::FrameProgram);
            return Ok(UnitOwner::Here(Some(pool.owner_turn(None)?)));
        }
        let own_row = row.is_some_and(|row| row != crate::process_result::RUNTIME_SINGLETON) && self.scheduled_rows(trait_name);
        match owner {
            Some(index) if own_row => {
                // A row of this kernel other than the message's own that a parked turn holds is that turn's: it is called
                // or sent, never stepped under the holder (P-058 L6).
                let row = row.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
                if self.owner_index == Some(index) && self.own_turn_here(&pool) && !TurnRow::claim(trait_name, row) && pool.row_held(owner, trait_name, row) {
                    if !self.viewer_waits() {
                        return Ok(UnitOwner::Send(pool, owner));
                    }
                    if parks && self.lane.holder_here() == Some(true) && !StepsInPlace::current() {
                        return Ok(UnitOwner::Call(pool, owner));
                    }
                }
                // A row is an owner of its own (P-058 L6): a dispatch nested in place never steps a sibling row of its
                // message's own (owner 2026-12-01).
                if self.nested_here() && TurnRow::is_other(trait_name, row) {
                    return Err(Self::refused_nested(trait_name, Some(row), owner, self.owner_index, false));
                }
                Ok(UnitOwner::Here(Some(pool.owner_turn(Some(index))?)))
            }
            _ => Ok(UnitOwner::Here(None)),
        }
    }

    /// Whether this thread runs a message of this kernel's own mailbox, other than a store frame's.
    fn own_turn_here(&self, pool: &OwnerPool) -> bool {
        MAILBOX_TURN.with(std::cell::Cell::get).is_some_and(|turn| turn.kind != MessageKind::Frame && turn.to == self.owner_index && turn.pool == pool as *const OwnerPool as usize)
    }

    /// Why this thread steps another owner's state in place (P-058 L0), the first that applies: a store frame's message,
    /// a store driver's pass on its asker's thread, a host's answer or the tick pass run as a mailbox message, else
    /// whichever kernel this is. A child run calls (L7) and a dispatch nested in place is refused, so neither steps here.
    fn foreign_step_reason(&self, pool: &OwnerPool, frame_work: bool) -> super::lane::ForeignStepReason {
        use super::lane::ForeignStepReason as Why;
        if frame_work {
            return Why::FrameRow;
        }
        if self.on_seam() {
            return Why::HeldLane;
        }
        match MAILBOX_TURN.with(std::cell::Cell::get).filter(|turn| turn.pool == pool as *const OwnerPool as usize).map(|turn| turn.kind) {
            Some(MessageKind::Completion) => Why::CompletionRow,
            Some(MessageKind::TickPass) => Why::ProgramTick,
            _ if self.owner_index.is_none() => Why::ProgramHost,
            _ => Why::RowKernel,
        }
    }

    /// Whether a unit this thread steps on another owner's state is a call to that owner (owner 2026-11-30 night, steps
    /// 4c and 4d): this is a session kernel, the thread runs its lane's outermost turn and nothing [`StepsInPlace`]
    /// marks, outside a store driver's run. A host's answer run as a row kernel's message calls the program's kernel
    /// (`owner` `None`) the same way. The program's and a row kernel's own mailbox turn whose drive parks on its calls
    /// (`parks`) calls any owner, a program session's step on the seam included (P-058 L6): the caller parks, calls are
    /// always admitted and a parked row turn holds only its own instance, so no two turns wait on each other. Everything
    /// else still steps the unit here under its owner's turn.
    fn calls_owners(&self, pool: &OwnerPool, owner: Option<usize>, parks: bool) -> bool {
        if StepsInPlace::current() || self.lane.holder_here() != Some(true) {
            return false;
        }
        if self.on_session_kernel(pool) {
            return !self.on_seam();
        }
        (parks && self.own_turn_here(pool)) || (owner.is_none() && self.completion_turn_here(pool) && !self.on_seam())
    }

    /// Whether this thread runs a viewer's dispatch nested in place (its session kernel's lane re-entered or answering
    /// a parked holder's ask), outside what [`StepsInPlace`] marks, a store driver's run and a host's answer's message
    /// (owner 2026-11-30 night, Q2).
    fn nested_in_place(&self, pool: &OwnerPool) -> bool {
        self.on_session_kernel(pool) && !StepsInPlace::current() && self.lane.holder_here() == Some(false) && !self.on_seam() && !self.completion_turn_here(pool)
    }

    /// Whether this thread runs a dispatch nested in place on this kernel: its lane re-entered, or answering its parked
    /// holder's ask (owner 2026-12-01).
    fn nested_here(&self) -> bool {
        self.lane.holder_here() == Some(false)
    }

    /// The refusal of a nested dispatch's unit on `owner`'s state, stepped from `from`; `held_lane` when the thread
    /// holds the callee's lane under an outer dispatch.
    fn refused_nested(trait_name: &str, row: Option<&str>, owner: Option<usize>, from: Option<usize>, held_lane: bool) -> KernelError {
        let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: owner_label(owner), from: owner_label(from) };
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, held_lane, "owner:nested-crossing-refused");
        KernelError::NestedCrossing(edge)
    }

    /// Whether this thread runs a host's answer, or the rest of one, as this scheduler kernel's own mailbox message (P-058
    /// slice 2, L3).
    fn completion_turn_here(&self, pool: &OwnerPool) -> bool {
        self.owner_index.is_some()
            && MAILBOX_TURN.with(std::cell::Cell::get).is_some_and(|turn| turn.kind == MessageKind::Completion && turn.to == self.owner_index && turn.pool == pool as *const OwnerPool as usize)
    }

    /// Whether this thread runs a store frame's message as its outermost drive, which parks on a call it waits on
    /// (P-058 L5): not a child run, not a dispatch nested in it.
    fn frame_turn_parks(&self, pool: &OwnerPool) -> bool {
        self.owner_index.is_some()
            && !StepsInPlace::current()
            && self.lane.holder_here() == Some(true)
            && MAILBOX_TURN.with(std::cell::Cell::get).is_some_and(|turn| turn.kind == MessageKind::Frame && turn.parkable && turn.to == self.owner_index && turn.pool == pool as *const OwnerPool as usize)
    }

    fn on_session_kernel(&self, pool: &OwnerPool) -> bool {
        self.owner_index.is_some_and(|index| index < pool.sessions)
    }

    pub(super) fn on_seam(&self) -> bool {
        self.sessions.seam_threads.read().contains(&orbital_core_base::sync::current_thread())
    }

    /// Send `unit` to owner `to` (a row kernel, or the program's kernel for `None`); its reply lands in the pending call.
    /// A caller that waits on it in place holds this kernel's lane meanwhile (owner 2026-11-30 night): the callee never
    /// calls, so it never needs a lane a caller holds. A parked caller gives the lane up (P5-4).
    pub(super) fn send_call(&self, pool: &Arc<OwnerPool>, to: Option<usize>, unit: super::dispatch_run::CalledUnit) -> PendingCall {
        let what = format!("{}:{}", unit.trait_name(), unit.event());
        let landing = self.call_landing(|| what.clone());
        let slot = Arc::new(CalledSlot::new(what, landing));
        pool.calls.lock().open += 1;
        let call = OwnerCall::new(Arc::clone(&slot), pool);
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %unit.trait_name(), event = %unit.event(), to = %owner_label(to), from = ?self.owner_index, "owner:call");
        pool.send(to, OwnerMessage::Call(Box::new(unit), call));
        pool.calls.lock().waiting += 1;
        PendingCall { slot, pool: Arc::downgrade(pool) }
    }

    /// Whether a unit of a dispatch driven here that must call another owner parks instead of waiting (P5-4): the drive
    /// may park ([`Self::parks_here`]) and nothing [`StepsInPlace`] marks runs.
    pub(crate) fn calls_park_here(&self) -> bool {
        !StepsInPlace::current() && self.parks_here()
    }

    /// This row kernel's turn on its own rows, held by a unit it was called for.
    pub(super) fn own_row_turn(&self) -> Result<Option<super::lane::LaneGuard>, KernelError> {
        match (self.owners.get(), self.owner_index) {
            (Some(pool), Some(index)) => pool.owner_turn(Some(index)).map(Some),
            _ => Ok(None),
        }
    }

    /// Each lock path site class's running total for this program (all zero before a pool serves it).
    pub(crate) fn lock_path_tables(&self) -> Vec<(&'static str, usize)> {
        super::lane::LockPath::ALL
            .iter()
            .map(|site| (site.table(), self.owners.get().map_or(0, |pool| usize::try_from(pool.lock_path.count(*site)).unwrap_or(usize::MAX))))
            .collect()
    }

    /// The foreign steps' running totals by reason (P-058 L0); they sum to `lockPathForeignSteps`.
    pub(crate) fn lock_path_reason_tables(&self) -> Vec<(&'static str, usize)> {
        super::lane::ForeignStepReason::ALL
            .iter()
            .map(|reason| (reason.table(), self.owners.get().map_or(0, |pool| usize::try_from(pool.lock_path.foreign_count(*reason)).unwrap_or(usize::MAX))))
            .collect()
    }

    /// The program's and row kernels' mailboxes a parked turn holds now (P-058 L1).
    pub(crate) fn owner_hold_count(&self) -> usize {
        self.owners.get().map_or(0, |pool| pool.session_calls.lock().owners.len())
    }

    /// The row instances parked row kernel turns hold now (P-058 L6).
    pub(crate) fn row_hold_count(&self) -> usize {
        self.owners.get().map_or(0, |pool| pool.session_calls.lock().rows.len())
    }

    /// The park and resume running totals for this program (all zero before a pool serves it).
    pub(crate) fn park_tables(&self) -> Vec<(&'static str, usize)> {
        match self.owners.get() {
            Some(pool) => {
                let mut rows = pool.parks.tables();
                rows.extend(pool.viewer_dispatches.times.tables());
                rows
            }
            None => {
                let mut rows = ParkCounts::default().tables();
                rows.extend(super::viewer_dispatch::ViewerTimes::default().tables());
                rows
            }
        }
    }

    /// The calls sent to row kernels and not yet answered, and the callers waiting on one.
    pub(crate) fn owner_call_counts(&self) -> (usize, usize) {
        self.owners.get().map_or((0, 0), |pool| {
            let calls = pool.calls.lock();
            (calls.open, calls.waiting)
        })
    }

    /// Open `handle` as the innermost host scope of this thread until the ticket drops: a run started here carries it.
    pub fn open_host_scope(&self, handle: HostHandle) -> HostScopeTicket {
        let thread = orbital_core_base::sync::current_thread();
        let id = self.host_scopes.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.host_scopes.open.lock().entry(thread).or_default().push((id, handle));
        HostScopeTicket { scopes: Arc::clone(&self.host_scopes), thread, id }
    }

    /// The innermost host scope open on this thread.
    pub(crate) fn current_host_scope(&self) -> Option<HostHandle> {
        self.host_scopes.open.lock().get(&orbital_core_base::sync::current_thread()).and_then(|stack| stack.last()).map(|(_, handle)| Arc::clone(handle))
    }

    /// The host scopes open across every thread.
    pub(crate) fn host_scope_count(&self) -> usize {
        self.host_scopes.open.lock().values().map(Vec::len).sum()
    }

    /// The scheduler a dispatch with a viewer runs on, when this is the program's kernel and a pool serves it
    /// (EXEC-CONC-10): the session this thread entered, else the viewer that asked for the program-session step it
    /// runs. A viewer's whole dispatch runs there, its program-wide units holding the program's turn, so the program's
    /// kernel never steps a session's instances and never waits on a session.
    pub(crate) fn session_owner(&self) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index.is_some() {
            return None;
        }
        let viewer = self.thread_session().or_else(|| self.thread_asker())?;
        self.viewer_owner(&viewer)
    }

    /// The scheduler `viewer`'s dispatches run on, once a pool serves this program.
    pub fn viewer_owner(&self, viewer: &str) -> Option<Arc<RuntimeKernel>> {
        let pool = self.owner_pool()?;
        Some(Arc::clone(&pool.schedulers[pool.session_scheduler(viewer)]))
    }

    /// `progress` of a dispatch `owner` runs, tagged so that resuming it on any kernel resumes it there.
    pub(crate) fn owned_by(progress: crate::resumable::Progress<crate::resumable::DispatchOutcomes>, owner: &Arc<RuntimeKernel>) -> crate::resumable::Progress<crate::resumable::DispatchOutcomes> {
        match progress {
            crate::resumable::Progress::Await { mut continuation, requests } => {
                continuation.owner = Some(Arc::clone(owner));
                crate::resumable::Progress::Await { continuation, requests }
            }
            done => done,
        }
    }

    /// The kernel that owns `site`'s row: a scheduler for a program-wide row once a pool serves the program, else this one.
    pub fn owner_of_site(self: &Arc<Self>, trait_name: &str, row: &str) -> Arc<RuntimeKernel> {
        if row == crate::process_result::RUNTIME_SINGLETON || !self.scheduled_rows(trait_name) {
            return Arc::clone(self);
        }
        match self.owner_pool() {
            Some(pool) => Arc::clone(&pool.schedulers[pool.scheduler_of(trait_name, row)]),
            None => Arc::clone(self),
        }
    }

    /// Hand the rows of a tick this kernel does not own to their schedulers; answers the rows it keeps. A viewer's rows
    /// go to that viewer's scheduler, which steps them in its session.
    pub(super) fn send_tick_rows(&self, trait_name: &str, tick: &str, session: Option<Arc<str>>, rows: Vec<(String, String)>) -> Vec<(String, String)> {
        if let Some(session) = session {
            let Some(pool) = self.owner_pool() else { return rows };
            let owner = pool.session_scheduler(&session);
            if Some(owner) == self.owner_index {
                return rows;
            }
            pool.send(Some(owner), OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), session: Some(session), rows });
            return Vec::new();
        }
        if !self.scheduled_rows(trait_name) {
            return rows;
        }
        let Some(pool) = self.owner_pool() else { return rows };
        let mut kept = Vec::new();
        let mut sent: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
        for (state_entity, row) in rows {
            let owner = pool.scheduler_of(trait_name, &row);
            if Some(owner) == self.owner_index {
                kept.push((state_entity, row));
            } else {
                sent.entry(owner).or_default().push((state_entity, row));
            }
        }
        for (owner, rows) in sent {
            pool.send(Some(owner), OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), session: None, rows });
        }
        kept
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod store_ask_frame_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn served() -> Arc<RuntimeKernel> {
        served_with(json!({ "name": "frames", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Driver", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
    }

    /// `Desk` sends `WORK` to the keyed row `Line`, a program-wide row a row kernel runs.
    fn keyed_rows() -> Arc<RuntimeKernel> {
        served_with(json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
                { "name": "Line", "linkedEntity": "Job",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    }

    fn served_with(program: serde_json::Value) -> Arc<RuntimeKernel> {
        let schema = from_json_value(&program).unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&crate::resumable::CallSite>, _: Value| {}),
        ));
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            Arc::new(move |request: &crate::resumable::IoRequest| native.answer(request)),
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    #[test]
    fn a_detached_delivery_to_a_store_asks_own_frame_steps_on_the_kernel_running_the_ask() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        owner.store_ask_frames.write().insert("store-9".to_string());
        let _detached = DetachedScope::enter();
        assert!(matches!(owner.unit_owner("Driver", Some("store-9")).unwrap(), UnitOwner::Here(_)));
    }

    #[test]
    fn control_a_detached_delivery_to_the_drivers_program_frame_is_sent_to_its_owner() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        owner.store_ask_frames.write().insert("store-9".to_string());
        let _detached = DetachedScope::enter();
        assert!(matches!(owner.unit_owner("Driver", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Send(..)));
    }

    // EXEC-CONC-10 (step 4c): a viewer's unit on a keyed row, stepped in its session kernel's outermost turn, is a call
    // to the row's kernel.
    #[test]
    fn a_viewers_unit_on_a_keyed_row_is_a_call_to_the_rows_kernel() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let _lane = owner.lane.enter(None).unwrap();
        assert!(matches!(owner.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
    }

    // A called unit runs detached: its own crossing to another owner is sent, never called, so a callee never waits
    // on a caller.
    #[test]
    fn a_called_units_own_crossing_is_sent_never_called() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let _lane = owner.lane.enter(None).unwrap();
        let _detached = DetachedScope::enter();
        assert!(matches!(owner.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Send(..)));
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let elsewhere = (0..512).map(|i| format!("r{i}")).find(|row| !Arc::ptr_eq(&kernel.owner_of_site("Line", row), &row_kernel)).expect("a row on another row kernel");
        assert!(matches!(row_kernel.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Send(..)));
    }

    // Control: only a session kernel calls; a row kernel a viewer waits on steps another row kernel's row in place.
    #[test]
    fn control_a_row_kernel_steps_another_row_kernels_row_in_place() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let elsewhere = (0..512).map(|i| format!("r{i}")).find(|row| !Arc::ptr_eq(&kernel.owner_of_site("Line", row), &row_kernel)).expect("a row on another row kernel");
        let _lane = row_kernel.lane.enter(None).unwrap();
        assert!(matches!(row_kernel.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Here(Some(_))));
    }

    // Owner 2026-11-30 night, Q2 (step 4e, replacing `a_dispatch_nested_in_place_steps_the_row_here`): a viewer's
    // dispatch nested in place that would have to call another owner fails, naming the edge.
    #[test]
    fn a_dispatch_nested_in_place_that_must_call_another_owner_is_refused_naming_the_edge() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let _lane = owner.lane.enter(None).unwrap();
        let _nested = owner.lane.enter(None).unwrap();
        let refused = match owner.unit_owner("Line", Some("k1")) {
            Err(KernelError::NestedCrossing(edge)) => {
                assert_eq!((edge.trait_name.as_str(), edge.row.as_deref()), ("Line", Some("k1")));
                edge.to_string()
            }
            Err(other) => panic!("refused with another error: {other}"),
            Ok(_) => panic!("a nested dispatch reached another owner's row"),
        };
        assert!(refused.contains("nested in place") && refused.contains("Line") && refused.contains("k1") && refused.contains("scheduler-"), "{refused}");
        assert!(matches!(owner.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)), Err(KernelError::NestedCrossing(edge)) if edge.to == "program"));
    }

    // Control: the same nested dispatch steps its own state (a store ask frame it runs), while a child run inside it
    // (EXEC-CONC-1a) is that nested dispatch's own work and is refused the row like it (owner 2026-12-01).
    #[test]
    fn control_a_nested_dispatch_steps_its_own_state_and_a_child_run_inside_it_is_refused_the_row() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let _lane = owner.lane.enter(None).unwrap();
        let _nested = owner.lane.enter(None).unwrap();
        let store_frame = "store-own";
        owner.store_ask_frames.write().insert(store_frame.to_string());
        assert!(matches!(owner.unit_owner("Desk", Some(store_frame)).unwrap(), UnitOwner::Here(None)));
        let _child = StepsInPlace::enter();
        assert!(matches!(owner.unit_owner("Line", Some("k1")), Err(KernelError::NestedCrossing(edge)) if edge.trait_name == "Line" && edge.row.as_deref() == Some("k1")));
    }

    // Step 4d: a viewer's unit on the program's own state (a `boot` singleton) is a call to the program's kernel.
    #[test]
    fn a_viewers_unit_on_a_program_singleton_is_a_call_to_the_programs_kernel() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let _lane = owner.lane.enter(None).unwrap();
        assert!(matches!(owner.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, None)));
    }

    // A store ask frame's messages step on a row kernel, never a session kernel or the program's, and one key always
    // steps on one kernel.
    #[test]
    fn a_store_frame_steps_on_the_row_kernel_its_key_chose() {
        let kernel = served();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        for frame in (0..64).map(|n| format!("store-{n}")) {
            let on = pool.frame_scheduler(&frame);
            assert!(on >= pool.sessions && on < pool.schedulers.len(), "frame {frame} steps on scheduler {on}");
            assert!(Arc::ptr_eq(&kernel.owner_of_frame(&frame), &pool.schedulers[on]));
            assert_eq!(pool.frame_scheduler(&frame), on);
        }
    }

    // A frame's work outermost on its row kernel outside any frame message (no shape a served host makes: a frame's message
    // calls, P-058 L5) reaching the program's own state takes the program's turn for that unit; the same work nested in
    // place on the row kernel is refused (owner 2026-12-01); a detached one reaching a row kernel's row still sends it.
    #[test]
    fn frame_work_on_a_row_kernel_steps_program_state_under_the_programs_turn() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let row_kernel = Arc::clone(&pool.schedulers[pool.frame_scheduler("store-1")]);
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _frame = FrameWork::enter();
        let turn = row_kernel.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap();
        assert!(matches!(turn, UnitOwner::Here(Some(_))));
        assert_eq!(kernel.lane.holder_here(), Some(true), "the unit holds the program's lane");
        drop(turn);
        {
            let _nested = row_kernel.lane.enter(None).unwrap();
            let steps = lock_path(&kernel, LockPath::ForeignStep);
            assert!(matches!(row_kernel.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)), Err(KernelError::NestedCrossing(edge)) if edge.to == "program"));
            assert_eq!(kernel.lane.holder_here(), None, "the refused unit took the program's lane");
            assert_eq!(lock_path(&kernel, LockPath::ForeignStep), steps);
        }
        let _detached = DetachedScope::enter();
        let row = (0..512).map(|i| format!("r{i}")).find(|row| Arc::ptr_eq(&kernel.owner_of_site("Line", row), &row_kernel)).expect("a row on the frame's kernel");
        assert!(matches!(row_kernel.unit_owner("Line", Some(&row)).unwrap(), UnitOwner::Send(_, Some(_))), "detached frame work sends to the row's owner as the program would");
    }

    fn tick_message() -> OwnerMessage {
        OwnerMessage::Tick { trait_name: "Line".to_string(), tick: "t".to_string(), session: None, rows: Vec::new() }
    }

    // A full mailbox refuses the next message instead of growing; the messages it holds stay.
    #[test]
    fn a_full_owner_mailbox_refuses_the_next_message() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let to = Some(pool.sessions);
        {
            let mut held = pool.mailbox(to).queue.lock();
            held.1 = true;
            held.0.extend((0..MAILBOX_BOUND).map(|_| tick_message()));
        }
        pool.send(to, tick_message());
        assert_eq!(pool.mailbox(to).queue.lock().0.len(), MAILBOX_BOUND);
        let mut held = pool.mailbox(to).queue.lock();
        held.0.clear();
        held.1 = false;
    }

    // Control: below the bound a message is held.
    #[test]
    fn control_a_mailbox_below_its_bound_holds_the_message() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let to = Some(pool.sessions);
        {
            let mut held = pool.mailbox(to).queue.lock();
            held.1 = true;
            held.0.extend((0..MAILBOX_BOUND - 1).map(|_| tick_message()));
        }
        pool.send(to, tick_message());
        assert_eq!(pool.mailbox(to).queue.lock().0.len(), MAILBOX_BOUND);
        let mut held = pool.mailbox(to).queue.lock();
        held.0.clear();
        held.1 = false;
    }

    /// `Desk` sends `WORK` to the keyed row `Line` and hears its own refused deliveries as `REJECTED`: its state names the
    /// reason (`full` for `mailbox-full`, `invalid` for `key-invalid`).
    fn rejecting_rows() -> Arc<RuntimeKernel> {
        let rejected = |reason: &str, to: &str| json!({ "from": "idle", "to": to, "event": "REJECTED", "guard": ["=", "@payload.reason", reason] });
        served_with(json!({ "name": "rejecting", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "listens": [{ "event": "DELIVERY_REJECTED", "triggers": "REJECTED", "source": { "kind": "orbital", "orbital": "Work", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "full" }, { "name": "invalid" }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] },
                      rejected("mailbox-full", "full"),
                      rejected("key-invalid", "invalid")] } },
                { "name": "Line", "linkedEntity": "Job",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WORK" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    }

    fn desk_state(kernel: &RuntimeKernel) -> String {
        kernel.get_state("Desk", None).map(|state| state.current_state).unwrap_or_default()
    }

    /// Fill `to`'s mailbox to its bound with messages nothing runs; [`empty_mailbox`] gives it back.
    fn fill_mailbox(pool: &OwnerPool, to: Option<usize>) {
        let mut held = pool.mailbox(to).queue.lock();
        held.1 = true;
        held.0.extend((0..MAILBOX_BOUND).map(|_| tick_message()));
    }

    fn empty_mailbox(pool: &OwnerPool, to: Option<usize>) {
        let mut held = pool.mailbox(to).queue.lock();
        held.0.clear();
        held.1 = false;
    }

    /// EXEC-QUEUE-9 / EXEC-CONC-10 (messages survey D3): a delivery a full row mailbox refuses reaches its emitter as
    /// `DELIVERY_REJECTED` `mailbox-full`, as a refused call reaches its caller.
    #[test]
    #[ignore = "G-ORBITAL-CORE-283: red until P-058 removes the defect"]
    fn a_full_mailbox_refuses_a_sent_delivery_back_to_its_emitter() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let to = kernel.owner_of_site("Line", "k1").owner_index;
        assert!(to.is_some(), "the keyed row is a row kernel's");
        fill_mailbox(&pool, to);
        let sent = {
            let _detached = DetachedScope::enter();
            kernel.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap())
        };
        let refused = pool.mailbox(to).queue.lock().0.len() == MAILBOX_BOUND;
        empty_mailbox(&pool, to);
        assert!(sent.is_ok(), "the emitting dispatch failed: {}", sent.err().map(|error| error.to_string()).unwrap_or_default());
        assert!(refused, "the full mailbox took the delivery");
        until("the emitter heard its delivery refused as mailbox-full", || desk_state(&kernel) == "full");
    }

    /// Control (EXEC-CONC-10): a call a full mailbox refuses is answered with the refusal: a viewer's unit on the keyed row,
    /// a call to the row's kernel, fails naming the full mailbox.
    #[test]
    fn control_a_full_mailbox_answers_a_refused_call_with_the_refusal() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let to = kernel.owner_of_site("Line", "k1").owner_index;
        fill_mailbox(&pool, to);
        let called = {
            let _viewer = kernel.enter_session("viewer");
            kernel.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap())
        };
        empty_mailbox(&pool, to);
        let error = match called {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the refused call was stepped"),
        };
        assert!(error.contains("mailbox is full"), "{error}");
    }

    /// Control (EXEC-QUEUE-9): a refusal the sending kernel makes itself (a key that is no row) reaches the emitter as
    /// `DELIVERY_REJECTED`, so the emitter's listen is live.
    #[test]
    fn control_a_refusal_the_sender_makes_itself_reaches_the_emitter() {
        let kernel = rejecting_rows();
        let _detached = DetachedScope::enter();
        kernel.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "" })).unwrap()).unwrap();
        assert_eq!(desk_state(&kernel), "invalid");
    }

    // A full frame mailbox refuses a driver's pass by failing the ask's call, so its asker never waits on it.
    #[test]
    fn a_full_frame_mailbox_fails_a_refused_pass() {
        let kernel = served();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-full".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into() }, ensure: None };
        let call = kernel.store_calls.own(&ask);
        {
            let _hold = pool.hold_frame("store-full");
            let mut frames = pool.frames.lock();
            let held = frames.iter_mut().find(|held| held.frame == "store-full").expect("the held frame");
            held.queue.extend((0..MAILBOX_BOUND).map(|_| FrameMessage::Completion(OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: true, entity_id: "store-full".into(), emit: Default::default() }, key: "k".into(), kind: CompletionKind::Ended, receipt: None })));
            drop(frames);
            let driver = kernel.idle_continuation();
            pool.send_to_frame("store-full", FrameMessage::Pass(Box::new(super::super::store_park::DriverPass { driver, call: call.clone() })));
            pool.frames.lock().iter_mut().for_each(|held| held.queue.clear());
        }
        assert!(call.ready(), "the refused pass's call was not ended");
        assert!(matches!(call.reply(), Some(Err(super::call::Down::Refused(why))) if why.contains("mailbox is full")));
        assert_eq!(kernel.frame_mailbox_count(), 0);
    }

    // A call whose message is dropped unrun (its owner or its mailbox went) wakes its caller with a failure, and the
    // call counts return to zero.
    #[test]
    fn an_owner_call_dropped_unanswered_wakes_its_caller_with_a_failure() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(kernel.owners.get().expect("the pool exists"));
        let slot = Arc::new(CalledSlot::default());
        pool.calls.lock().open += 1;
        drop(OwnerCall::new(Arc::clone(&slot), &pool));
        assert!(slot.wait().is_err(), "the caller was not woken with a failure");
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    // P5-4: a caller parked on a call is woken once when the callee's owner ends without answering (its mailbox or its
    // kernel went), and finds the failure in the slot.
    #[test]
    fn a_parked_callers_wake_runs_once_when_its_owner_ends_unanswered() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(kernel.owners.get().expect("the pool exists"));
        let slot = Arc::new(CalledSlot::default());
        pool.calls.lock().open += 1;
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&woken);
        slot.when_ready(Box::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 0, "woken before any reply");
        drop(OwnerCall::new(Arc::clone(&slot), &pool));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(slot.ready());
        assert!(slot.wait().is_err_and(|error| error.to_string().contains("owner ended")));
        assert!(slot.ready(), "a taken reply reads as not landed");
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    // A wake registered after the reply landed runs at once; a second reply does not replace the first.
    #[test]
    fn a_wake_registered_after_the_reply_runs_at_once_and_the_first_reply_stands() {
        let slot = CalledSlot::default();
        slot.fill(Err(super::call::Down::Ended("first".to_string())));
        slot.fill(Err(super::call::Down::Ended("second".to_string())));
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&woken);
        slot.when_ready(Box::new(move || seen.store(true, std::sync::atomic::Ordering::SeqCst)));
        assert!(woken.load(std::sync::atomic::Ordering::SeqCst));
        assert!(slot.wait().is_err_and(|error| error.to_string().contains("first")));
    }

    // A pending call counts its caller as waiting until it is waited out or dropped unapplied (a parked dispatch dropped).
    #[test]
    fn a_pending_call_dropped_unapplied_stops_counting_its_caller() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(kernel.owners.get().expect("the pool exists"));
        pool.calls.lock().waiting += 1;
        let pending = PendingCall { slot: Arc::new(CalledSlot::default()), pool: Arc::downgrade(&pool) };
        assert_eq!(kernel.owner_call_counts(), (0, 1));
        drop(pending);
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    use super::super::lane::LockPath;

    fn lock_path(kernel: &RuntimeKernel, site: LockPath) -> u64 {
        kernel.owners.get().map_or(0, |pool| pool.lock_path.count(site))
    }

    fn until(what: &str, ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    // P-058 slice 0: a thread that runs no owner's message taking an owner kernel's lane is a host entry, counted once
    // however often it re-enters.
    #[test]
    fn a_host_threads_entry_into_an_owner_kernels_lane_is_counted_once() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let before = lock_path(&kernel, LockPath::HostEntry);
        {
            let _outer = owner.lane.enter(None).unwrap();
            let _inner = owner.lane.enter(None).unwrap();
        }
        drop(kernel.lane.enter(None).unwrap());
        assert_eq!(lock_path(&kernel, LockPath::HostEntry), before + 2);
    }

    // Slice 0: a row kernel stepping another row kernel's row in place is a foreign step; a session kernel's call to the
    // row's kernel is none.
    #[test]
    fn a_row_kernel_stepping_another_row_kernels_row_counts_a_foreign_step_and_a_call_counts_none() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let elsewhere = (0..512).map(|i| format!("r{i}")).find(|row| !Arc::ptr_eq(&kernel.owner_of_site("Line", row), &row_kernel)).expect("a row on another row kernel");
        let (steps, fallbacks) = (lock_path(&kernel, LockPath::ForeignStep), lock_path(&kernel, LockPath::HeldLaneFallback));
        {
            let _lane = row_kernel.lane.enter(None).unwrap();
            assert!(matches!(row_kernel.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Here(Some(_))));
        }
        assert_eq!(lock_path(&kernel, LockPath::ForeignStep), steps + 1);
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        {
            let _lane = owner.lane.enter(None).unwrap();
            assert!(matches!(owner.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
        }
        assert_eq!(lock_path(&kernel, LockPath::ForeignStep), steps + 1, "a call counted as a foreign step");
        assert_eq!(lock_path(&kernel, LockPath::HeldLaneFallback), fallbacks);
    }

    // Owner 2026-12-01, replacing slice 0's held-lane fallback: a session kernel's dispatch begun under a dispatch that
    // holds the program's lane is nested in it; its unit on the program's singleton is refused naming the edge, never
    // stepped in place, and neither a fallback nor a foreign step is counted.
    #[test]
    fn a_turn_holding_the_callees_lane_is_refused_and_counts_no_fallback() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let (steps, fallbacks) = (lock_path(&kernel, LockPath::ForeignStep), lock_path(&kernel, LockPath::HeldLaneFallback));
        let _program = kernel.lane.enter(None).unwrap();
        let _session = owner.lane.enter(None).unwrap();
        match owner.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)) {
            Err(KernelError::NestedCrossing(edge)) => {
                assert_eq!(edge.trait_name, "Desk");
                assert_eq!(edge.to, "program");
                assert!(edge.from.starts_with("scheduler-"), "{edge}");
            }
            Err(other) => panic!("refused with another error: {other}"),
            Ok(_) => panic!("a dispatch under the program's lane stepped the program's singleton in place"),
        }
        assert_eq!(lock_path(&kernel, LockPath::HeldLaneFallback), fallbacks);
        assert_eq!(lock_path(&kernel, LockPath::ForeignStep), steps);
    }

    /// A runnable whose one turn takes `kernel`'s lane and lets it go.
    struct EntersLane {
        kernel: Arc<RuntimeKernel>,
        done: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Runnable for EntersLane {
        fn turn(&self) -> TurnEnd {
            drop(self.kernel.lane.enter(None));
            self.done.store(true, std::sync::atomic::Ordering::SeqCst);
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            "enters-lane".to_string()
        }

        fn abandoned(&self) {}
    }

    // Slice 0: a scheduler thread waiting for an owner kernel's lane another holder has is a lane wait.
    #[test]
    fn a_scheduler_thread_waiting_for_an_owner_kernels_lane_counts_a_lane_wait() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let before = lock_path(&kernel, LockPath::LaneWait);
        let held = row_kernel.lane.enter(None).unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let run: super::super::scheduler::Ready = Arc::new(EntersLane { kernel: Arc::clone(&row_kernel), done: Arc::clone(&done) });
        assert!(super::super::scheduler::Schedulers::shared().enqueue(run, 0).is_ok(), "no scheduler thread runs");
        until("the scheduler thread waits for the lane", || row_kernel.lane.waiting() == 1);
        assert_eq!(lock_path(&kernel, LockPath::LaneWait), before + 1);
        drop(held);
        until("the scheduler thread took the lane and let it go", || done.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(lock_path(&kernel, LockPath::LaneWait), before + 1);
    }

    fn idle_holding(pool: &OwnerPool, to: Option<usize>, messages: usize) -> bool {
        let held = pool.mailbox(to).queue.lock();
        !held.1 && held.0.len() == messages
    }

    // P-058 slice 1: a row kernel's message whose lane another holds stays in the mailbox, the mailbox idle and no thread
    // waiting on the lane; the lane's release runs it.
    #[test]
    fn a_message_for_a_kernel_whose_lane_is_held_waits_in_its_mailbox_and_runs_once_the_lane_is_free() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let to = Some(pool.sessions);
        let lane = Arc::clone(&pool.schedulers[pool.sessions].lane);
        let held = lane.enter(None).unwrap();
        pool.send(to, tick_message());
        until("the message is postponed", || idle_holding(&pool, to, 1));
        assert_eq!(lane.waiting(), 0, "the message waits on the lane, not in its mailbox");
        drop(held);
        until("the message ran once the lane was freed", || idle_holding(&pool, to, 0));
    }

    // Control: the program's mailbox is not postponed by its lane (host threads queue on it in arrival order): its message
    // is taken and waits on the lane.
    #[test]
    fn control_a_program_message_whose_lane_is_held_waits_on_the_lane() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let held = kernel.lane.enter(None).unwrap();
        pool.send(None, tick_message());
        until("the program's message waits on its lane", || kernel.lane.waiting() == 1);
        drop(held);
        until("the message ran once the lane was freed", || idle_holding(&pool, None, 0) && kernel.lane.waiting() == 0);
    }

    use super::super::lane::ForeignStepReason;

    fn reason(kernel: &RuntimeKernel, why: ForeignStepReason) -> u64 {
        kernel.owners.get().map_or(0, |pool| pool.lock_path.foreign_count(why))
    }

    /// `step` counts exactly one foreign step, under `why`, and the total with it.
    fn counts_one_foreign_step(kernel: &RuntimeKernel, why: ForeignStepReason, step: impl FnOnce()) {
        let total = lock_path(kernel, LockPath::ForeignStep);
        let before: Vec<u64> = ForeignStepReason::ALL.iter().map(|r| reason(kernel, *r)).collect();
        step();
        let after: Vec<u64> = ForeignStepReason::ALL.iter().map(|r| reason(kernel, *r)).collect();
        let moved: Vec<ForeignStepReason> = ForeignStepReason::ALL.iter().zip(before.iter().zip(&after)).filter(|(_, (b, a))| a != b).map(|(r, _)| *r).collect();
        assert_eq!(moved, vec![why], "the step counted under {moved:?}");
        assert_eq!(after.iter().sum::<u64>(), before.iter().sum::<u64>() + 1);
        assert_eq!(lock_path(kernel, LockPath::ForeignStep), total + 1, "the reasons and the total disagree");
    }

    fn mailbox_turn(pool: &Arc<OwnerPool>, to: Option<usize>, kind: MessageKind) -> InMailboxTurn {
        InMailboxTurn::enter(MailboxTurn { pool: Arc::as_ptr(pool) as usize, to, parkable: false, lent: false, kind })
    }

    fn row_elsewhere(kernel: &Arc<RuntimeKernel>, row_kernel: &Arc<RuntimeKernel>) -> String {
        (0..512).map(|i| format!("r{i}")).find(|row| !Arc::ptr_eq(&kernel.owner_of_site("Line", row), row_kernel)).expect("a row on another row kernel")
    }

    // L0: a host's answer run as a row kernel's message stepping another row kernel's row counts `completion-row`.
    #[test]
    fn a_completion_messages_foreign_step_counts_completion_row() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, &row_kernel);
        let pool = Arc::clone(kernel.owners.get().expect("the pool exists"));
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _turn = mailbox_turn(&pool, row_kernel.owner_index, MessageKind::Completion);
        counts_one_foreign_step(&kernel, ForeignStepReason::CompletionRow, || assert!(matches!(row_kernel.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // L0: a store frame's message stepping the program's singleton counts `frame-program`.
    #[test]
    fn a_frames_step_of_program_state_counts_frame_program() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let row_kernel = Arc::clone(&pool.schedulers[pool.frame_scheduler("store-1")]);
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _frame = FrameWork::enter();
        counts_one_foreign_step(&kernel, ForeignStepReason::FrameProgram, || assert!(matches!(row_kernel.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // L0: a store frame's message a viewer waits on stepping a keyed row counts `frame-row`.
    #[test]
    fn a_frames_step_of_a_row_counts_frame_row() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let row_kernel = Arc::clone(&pool.schedulers[pool.frame_scheduler("store-1")]);
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _frame = FrameWork::enter();
        counts_one_foreign_step(&kernel, ForeignStepReason::FrameRow, || assert!(matches!(row_kernel.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // L0: the program's tick pass stepping a keyed row counts `program-tick`.
    #[test]
    fn the_tick_passs_foreign_step_counts_program_tick() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let _lane = kernel.lane.enter(None).unwrap();
        let _turn = mailbox_turn(&pool, None, MessageKind::TickPass);
        counts_one_foreign_step(&kernel, ForeignStepReason::ProgramTick, || assert!(matches!(kernel.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // L0: a host's thread on the program's kernel stepping a keyed row counts `program-host`.
    #[test]
    fn a_host_threads_foreign_step_on_the_program_counts_program_host() {
        let kernel = keyed_rows();
        let _ = kernel.owner_pool();
        let _lane = kernel.lane.enter(None).unwrap();
        counts_one_foreign_step(&kernel, ForeignStepReason::ProgramHost, || assert!(matches!(kernel.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // L0: a row kernel stepping another row kernel's row counts `row-kernel`.
    #[test]
    fn a_row_kernels_foreign_step_counts_row_kernel() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, &row_kernel);
        let _lane = row_kernel.lane.enter(None).unwrap();
        counts_one_foreign_step(&kernel, ForeignStepReason::RowKernel, || assert!(matches!(row_kernel.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // Owner 2026-12-01 ("Refuse, Erlang's way"), replacing L0's `nested` count: a dispatch nested in place on a row kernel
    // that would step another row kernel's row is refused naming the edge, and no foreign step is counted.
    #[test]
    fn a_nested_dispatch_on_a_row_kernel_reaching_another_row_kernels_row_is_refused_and_counts_nothing() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, &row_kernel);
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _nested = row_kernel.lane.enter(None).unwrap();
        let before: Vec<u64> = ForeignStepReason::ALL.iter().map(|r| reason(&kernel, *r)).collect();
        let (steps, fallbacks) = (lock_path(&kernel, LockPath::ForeignStep), lock_path(&kernel, LockPath::HeldLaneFallback));
        match row_kernel.unit_owner("Line", Some(&elsewhere)) {
            Err(KernelError::NestedCrossing(edge)) => {
                assert_eq!((edge.trait_name.as_str(), edge.row.as_deref()), ("Line", Some(elsewhere.as_str())));
                assert!(edge.to.starts_with("scheduler-") && edge.from.starts_with("scheduler-") && edge.to != edge.from, "{edge}");
            }
            Err(other) => panic!("refused with another error: {other}"),
            Ok(_) => panic!("a nested dispatch on a row kernel stepped another row kernel's row"),
        }
        assert_eq!(ForeignStepReason::ALL.iter().map(|r| reason(&kernel, *r)).collect::<Vec<u64>>(), before);
        assert_eq!((lock_path(&kernel, LockPath::ForeignStep), lock_path(&kernel, LockPath::HeldLaneFallback)), (steps, fallbacks));
    }

    fn sibling_of(kernel: &Arc<RuntimeKernel>, row_kernel: &Arc<RuntimeKernel>, own: &str) -> String {
        (0..512).map(|i| format!("r{i}")).find(|row| row != own && Arc::ptr_eq(&kernel.owner_of_site("Line", row), row_kernel)).expect("a sibling row on the same row kernel")
    }

    // Owner 2026-12-01: a row is an owner of its own, so a dispatch nested in place in row `k1`'s message on its row kernel
    // is refused a sibling row of the same kernel, naming it; its own row stays its own.
    #[test]
    fn a_nested_dispatch_in_a_rows_message_is_refused_a_sibling_row_on_the_same_kernel() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let sibling = sibling_of(&kernel, &row_kernel, "k1");
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _nested = row_kernel.lane.enter(None).unwrap();
        let _own = TurnRow::enter(Some(("Line".to_string(), "k1".to_string())));
        let steps = lock_path(&kernel, LockPath::ForeignStep);
        assert!(matches!(row_kernel.unit_owner("Line", Some(&sibling)), Err(KernelError::NestedCrossing(edge)) if edge.trait_name == "Line" && edge.row.as_deref() == Some(sibling.as_str())));
        assert!(matches!(row_kernel.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here(Some(_))), "the nested dispatch was refused its own row");
        assert_eq!(lock_path(&kernel, LockPath::ForeignStep), steps);
    }

    // Control: the row kernel's outermost turn in `k1`'s message still steps the sibling row here.
    #[test]
    fn control_an_outermost_turn_in_a_rows_message_steps_a_sibling_row_here() {
        let kernel = keyed_rows();
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let sibling = sibling_of(&kernel, &row_kernel, "k1");
        let _lane = row_kernel.lane.enter(None).unwrap();
        let _own = TurnRow::enter(Some(("Line".to_string(), "k1".to_string())));
        assert!(matches!(row_kernel.unit_owner("Line", Some(&sibling)).unwrap(), UnitOwner::Here(Some(_))));
    }

    // L0: a store driver's pass run in place on its asker's thread stepping a keyed row counts `held-lane`.
    #[test]
    fn a_driver_pass_in_place_steps_count_held_lane() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let _lane = owner.lane.enter(None).unwrap();
        let _seam = owner.enter_store_seam();
        counts_one_foreign_step(&kernel, ForeignStepReason::HeldLane, || assert!(matches!(owner.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here(Some(_)))));
    }

    // P-058 L1: a turn of a row kernel's mailbox parked on a store call holds that kernel: its other messages wait; the
    // rest of the turn goes to the front of the mailbox past its bound once the call's reply lands, and runs; once it has
    // given the hold back, the others run again.
    #[test]
    fn a_parked_row_turn_holds_its_kernel_and_its_rest_bypasses_a_full_mailbox() {
        let kernel = served();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let to = Some(pool.sessions);
        let row_kernel = pool.kernel(to).expect("a row kernel");
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-held".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into() }, ensure: None };
        let call = kernel.store_calls.own(&ask);
        {
            let mut held = pool.mailbox(to).queue.lock();
            held.1 = true;
            held.0.extend((0..MAILBOX_BOUND).map(|_| tick_message()));
        }
        let hold = row_kernel.hold_parked_owner(None);
        assert!(hold.as_ref().is_some_and(|hold| matches!(hold.hold, Hold::Row(index) if Some(index) == to)));
        assert_eq!(kernel.owner_hold_count(), 1);
        let turn = YieldedTurn { continuation: kernel.idle_continuation(), held: Box::new(()), what: "held".into(), viewer: false, completion: false, session_turn: hold, abandoned: false, resume: None, parked_ns: 0 };
        pool.park(to, turn, &call);
        let runner = pool.runner.upgrade();
        assert_eq!(pool.runnable_at(to, &pool.mailbox(to).queue.lock().0, runner.as_ref()), None, "a message of a held kernel ran");
        call.give_up();
        let rest = {
            let mut held = pool.mailbox(to).queue.lock();
            assert_eq!(held.0.len(), MAILBOX_BOUND + 1, "the parked turn's rest was refused by the bound");
            assert!(matches!(held.0.front(), Some(OwnerMessage::Continue(turn)) if turn.resume.is_some()));
            assert_eq!(pool.runnable_at(to, &held.0, runner.as_ref()), Some(0), "the held kernel's own rest did not run first");
            held.0.pop_front()
        };
        drop(rest);
        assert_eq!(kernel.owner_hold_count(), 0, "the rest's hold was not given back");
        let mut held = pool.mailbox(to).queue.lock();
        assert_eq!(pool.runnable_at(to, &held.0, runner.as_ref()), Some(0), "the kernel's other messages stay postponed");
        held.0.clear();
        held.1 = false;
    }

    // P-058 L6: a row kernel's parked turn that knows its own row holds that instance only: a message for another row of
    // the kernel runs meanwhile, one for the held row waits; once the hold is given back they run in arrival order.
    #[test]
    fn a_parked_row_turn_that_knows_its_row_holds_only_that_instance() {
        let kernel = keyed_rows();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        let row_kernel = kernel.owner_of_site("Line", "k1");
        let to = row_kernel.owner_index;
        let other = (0..512).map(|i| format!("r{i}")).find(|row| Arc::ptr_eq(&kernel.owner_of_site("Line", row), &row_kernel)).expect("another row on the same kernel");
        let hold = {
            let _own = TurnRow::enter(Some(("Line".to_string(), "k1".to_string())));
            row_kernel.hold_parked_owner(None)
        };
        assert!(hold.as_ref().is_some_and(|hold| matches!(&hold.hold, Hold::Instance(index, trait_name, row) if Some(*index) == to && trait_name == "Line" && row == "k1")));
        assert_eq!((kernel.owner_hold_count(), kernel.row_hold_count()), (0, 1), "the whole kernel is held");
        let tick = |row: &str| OwnerMessage::Tick { trait_name: "Line".to_string(), tick: "t".to_string(), session: None, rows: vec![(row.to_string(), row.to_string())] };
        let deliver = |row: &str| OwnerMessage::Deliver(VecDeque::new(), Some(Box::new(("Line".to_string(), row.to_string()))));
        let runner = pool.runner.upgrade();
        let queue = VecDeque::from([tick("k1"), deliver("k1"), deliver(&other)]);
        assert_eq!(pool.runnable_at(to, &queue, runner.as_ref()), Some(2), "only the other row's message may run while k1 is held");
        assert!(pool.row_held(to, "Line", "k1") && !pool.row_held(to, "Line", &other));
        drop(hold);
        assert_eq!(kernel.row_hold_count(), 0, "the instance's hold was not given back");
        assert_eq!(pool.runnable_at(to, &queue, runner.as_ref()), Some(0));
    }

    // L1: a park its runner never made (a crash between the drive and the park) gives its owner's hold back with the
    // message; a session kernel's turn with no session holds nothing.
    #[test]
    fn an_unclaimed_parked_hold_is_given_back() {
        let kernel = served();
        let pool = Arc::clone(&kernel.owner_pool().expect("a served program has a pool"));
        stash_parked_session_turn(kernel.hold_parked_owner(None));
        assert_eq!(kernel.owner_hold_count(), 1, "the program's turn is not held");
        drop(take_parked_session_turn());
        assert_eq!(kernel.owner_hold_count(), 0);
        assert!(pool.kernel(Some(0)).expect("a session kernel").hold_parked_owner(None).is_none());
    }

    /// A program whose session trait `Beat` reads the store-bound `Ticket` t1 on its `pulse` tick; the `Rows` driver
    /// answers only once its keyed `os/wait` completes.
    fn tick_store_program() -> serde_json::Value {
        json!({ "name": "tick-parks", "typeContractVersion": 1, "orbitals": [
            { "name": "Tickets",
              "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
                  "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
              "traits": [], "pages": [] },
            { "name": "Main",
              "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
              "traits": [{ "name": "Beat", "linkedEntity": "Item",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": [
                      { "from": "idle", "to": "asking", "event": "ASK" },
                      { "from": "asking", "to": "asking", "event": "SEEN", "effects": [["set", "@entity.n", 1]] },
                      { "from": "asking", "to": "asking", "event": "UNSEEN", "effects": [["set", "@entity.n", 2]] }] },
                  "ticks": [{ "name": "pulse", "interval": 100, "runsInBackground": true,
                      "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] }] }],
              "pages": [] },
            { "name": "Rows",
              "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }],
                      "transitions": [
                          { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED" } }]] },
                          { "from": "ready", "to": "ready", "event": "WAITED", "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] }] } }],
              "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
        ] })
    }

    /// A served kernel whose host defers every keyed `os/*` ask and records it.
    struct Deferring {
        kernel: Arc<RuntimeKernel>,
        sink: Arc<crate::os_host::completion::KernelCompletionSink>,
        asked: Arc<orbital_core_base::sync::Mutex<Vec<(String, crate::resumable::CallSite)>>>,
        _handles: Arc<crate::os_host::OsHandles>,
    }

    fn deferring(program: serde_json::Value) -> Deferring {
        let schema = from_json_value(&program).unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&crate::resumable::CallSite>, _: Value| {}),
        ));
        let asked: Arc<orbital_core_base::sync::Mutex<Vec<(String, crate::resumable::CallSite)>>> = Arc::default();
        let recorded = Arc::clone(&asked);
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            Arc::new(move |request: &crate::resumable::IoRequest| match request {
                crate::resumable::IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                    recorded.lock().push((key.clone(), site.clone()));
                    crate::resumable::IoAnswer::ServiceDeferred
                }
                other => native.answer(other),
            }),
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        Deferring { kernel, sink, asked, _handles: handles }
    }

    /// Complete every ask the host deferred, as it is deferred, until `done`.
    fn complete_asks_until(served: &Deferring, what: &str, done: impl Fn() -> bool) {
        use crate::os_host::completion::OsCompletionSink;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut completed = 0;
        loop {
            let fresh: Vec<(String, crate::resumable::CallSite)> = served.asked.lock()[completed..].to_vec();
            for (key, site) in fresh {
                let sink = Arc::clone(&served.sink);
                std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
                completed += 1;
            }
            if done() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn park_row(kernel: &RuntimeKernel, name: &str) -> usize {
        kernel.park_tables().into_iter().find(|(row, _)| *row == name).map_or(0, |(_, count)| count)
    }

    fn beat_n(kernel: &RuntimeKernel, session: &str) -> Option<f64> {
        let _session = kernel.enter_session(session);
        kernel.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").and_then(Value::as_number)
    }

    /// `session`'s `Beat` asked, then its `pulse` sent to its session kernel as a tick message, parked on its store call.
    fn tick_parked(served: &Deferring, session: &str) -> usize {
        {
            let _session = served.kernel.enter_session(session);
            served.kernel.dispatch("Beat", None, "ASK", Value::Null).unwrap();
        }
        let parks = park_row(&served.kernel, "parksOnStoreCalls");
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        assert!(served.kernel.send_tick_rows("Beat", "pulse", Some(Arc::from(session)), vec![(singleton.clone(), singleton)]).is_empty(), "the session's kernel, not the program's, owns its tick");
        until("the tick parked on its store call", || served.kernel.parked_call_count() == 1 && !served.asked.lock().is_empty());
        assert_eq!(served.kernel.session_call_counts().0, 1, "the parked tick's session does not keep its turn");
        assert_eq!(park_row(&served.kernel, "parksOnStoreCalls"), parks + 1);
        parks
    }

    // P-058 L1: a tick message on a session kernel whose step reads a store parks: its thread goes back, its session
    // keeps its turn, and once the driver answers the tick's step ends as a tick waited out in place ends.
    #[test]
    fn a_tick_message_that_reads_a_store_parks_and_ends_once_the_driver_answers() {
        let served = deferring(tick_store_program());
        tick_parked(&served, "ana");
        complete_asks_until(&served, "the parked tick ended", || beat_n(&served.kernel, "ana") == Some(1.0) && !served.kernel.owner_work_in_flight());
        assert_eq!(served.kernel.parked_call_count(), 0);
        assert_eq!(served.kernel.session_call_counts(), (0, 0));
        assert_eq!(park_row(&served.kernel, "parkResumesNotReady"), 0, "a parked tick was resumed before its reply landed");
    }

    // L1, failure twin: the session ends while its tick is parked: the tick is dropped, its session's turn given back at
    // once, and once the driver answers the call's frame ends and nothing is left.
    #[test]
    fn a_session_ended_while_its_tick_is_parked_drops_the_tick_and_gives_its_turn_back() {
        let served = deferring(tick_store_program());
        tick_parked(&served, "bo");
        served.kernel.free_session("bo");
        until("the session's turn was given back", || served.kernel.session_call_counts().0 == 0);
        complete_asks_until(&served, "the abandoned tick's call ended", || served.kernel.parked_call_count() == 0 && served.kernel.frame_mailbox_count() == 0 && !served.kernel.owner_work_in_flight());
        assert!(served.kernel.session_ended("bo"));
        assert_eq!(served.kernel.owner_hold_count(), 0);
    }
}
