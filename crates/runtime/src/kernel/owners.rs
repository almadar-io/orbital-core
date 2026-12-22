//! Who owns each trait's state, and which `listens` edges cross owners (P-057 Phase 4, the owners fact). An owner is
//! the unit Erlang calls a process: a viewer's session, the program's one shared instance (a `boot` trait or a store
//! driver), or a keyed row (EXEC-STEP-1a). A delivery along an edge that crosses owners is a message from one owner to
//! another; one that stays inside an owner is that owner's own work. Both kernels read this fact from
//! `program/inputs { owners: true }` and never derive it again.

use super::*;
use super::scheduler::{Runnable, TurnEnd};
use crate::resumable::AskRun;
use super::process::{Origin, ProcessId, Work};

mod proc_submit;
mod sched_submit;
mod clock_submit;
#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod cycle_tests;
pub(super) use proc_submit::{ProcCommand, ProcFailure};
pub(super) use sched_submit::SchedCommand;
pub(super) use clock_submit::ClockCommand;
use std::collections::BTreeMap;

/// The class of owner a trait's state belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwnerClass {
    /// One instance per viewer's session.
    Session,
    /// One program-wide instance: a `boot` trait, or a trait of a store driver's orbital.
    Shared,
    /// One owner per row: deliveries reach it by a `per` key.
    Row,
}

/// One outcome's owner: its class, its id, and whether it crossed from its run's first owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeOwner {
    pub class: OwnerClass,
    pub id: String,
    pub crossing: bool,
}

/// The owner class an outcome's step ran on, and whether it crossed from its run's first owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerStep {
    pub owner: OwnerClass,
    pub crossing: bool,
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
        let declared = self.program().trait_definitions.get(trait_name).and_then(|def| def.declared_step_owner());
        if declared == Some(orbital_core_base::schema::types::StepOwner::Row) || (declared.is_none() && self.program().listeners.is_keyed(trait_name)) {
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
        let mut names: Vec<String> = self.program().trait_definitions.keys().cloned().collect();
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
        for (target, listeners) in self.program().listeners.all().clone() {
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

    /// Each outcome's [`OwnerStep`] in one dispatch's outcomes (EXEC-CONC-10), as both kernels report them:
    /// [`Self::outcome_owners_in`] for one run in no named session.
    pub fn outcome_owners(&self, outcomes: &[(String, crate::process_result::ProcessEventResult)]) -> Vec<OwnerStep> {
        self.outcome_owners_in(outcomes, None, &[0]).into_iter().map(|owner| OwnerStep { owner: owner.class, crossing: owner.crossing }).collect()
    }

    /// Each outcome's owner (EXEC-CONC-10), the one rule every answer and hop reports: a session's traits are one owner
    /// (`session:<id>` when the session it stepped in is named in `sessions`, else `session`), a row of a keyed trait is
    /// its own (`<trait>#<row>`), any other trait is its own. The outcomes are runs beginning at `starts` (a tick pass
    /// fires each tick as a run of its own, G-ORBITAL-CORE-265); a step crosses when its owner is not its run's first.
    pub fn outcome_owners_in(
        &self,
        outcomes: &[(String, crate::process_result::ProcessEventResult)],
        sessions: Option<&[Option<std::sync::Arc<str>>]>,
        starts: &[usize],
    ) -> Vec<OutcomeOwner> {
        let ids: Vec<(OwnerClass, String)> = outcomes
            .iter()
            .enumerate()
            .map(|(at, (trait_name, result))| {
                let class = self.owner_class(trait_name);
                let row = crate::process_result::public_entity_id(&result.entity_id);
                let id = match class {
                    OwnerClass::Session => match sessions.and_then(|sessions| sessions.get(at)).and_then(Option::as_ref) {
                        Some(session) => format!("session:{session}"),
                        None => "session".to_string(),
                    },
                    OwnerClass::Row if !row.is_empty() && row != crate::process_result::RUNTIME_SINGLETON => format!("{trait_name}#{row}"),
                    _ => trait_name.to_string(),
                };
                (class, id)
            })
            .collect();
        ids.iter()
            .enumerate()
            .map(|(at, (class, id))| {
                let start = starts.iter().rev().find(|start| **start <= at).copied().unwrap_or(0);
                OutcomeOwner { class: *class, id: id.clone(), crossing: ids.get(start).is_some_and(|(_, first)| first != id) }
            })
            .collect()
    }

    /// The hops of `outcomes`, each with its owner (P-058 W19b-4): the owners are decided over every outcome, then the
    /// executed steps kept.
    pub fn hops_of(&self, outcomes: &[(String, crate::process_result::ProcessEventResult)], with_effects: bool) -> Vec<crate::effects::response::TransitionHop> {
        crate::effects::response::TransitionHop::of_outcomes_owned(outcomes, &self.outcome_owners(outcomes), with_effects)
    }

    /// Stamp `response` with the hops of `outcomes` the host ran ([`Self::hops_of`]).
    pub fn stamp_hops(&self, response: &mut crate::effects::response::EventResponse, outcomes: &[(String, crate::process_result::ProcessEventResult)]) {
        let hops = self.hops_of(outcomes, self.hop_effects());
        response.transitions = (!hops.is_empty()).then_some(hops);
    }
}

/// Who waits on a due tick a host's own pass sent: its program session's outcomes, and the route mount it holds open.
pub(crate) struct DueWaiter {
    pub(crate) reply: super::viewer_dispatch::ViewerReplyTo,
    pub(crate) _ticket: Option<super::mount_barrier::LineageTicket>,
    /// The ask the parked turn that waits on this tick waits for ([`OwnerMessage::for_ask`]).
    pub(crate) for_ask: Option<super::process_drive::AskId>,
    /// The waiter only answers the tick: the runner still reports what it did.
    pub(crate) report: bool,
    /// The works of the turn that waits on this tick.
    pub(crate) origin: Origin,
}

/// What one owner sends another (EXEC-CONC-11): deliveries along crossing edges, in the order the sender made them,
/// or a tick's firing on rows the receiver owns, in the session that armed them (`None` for the program session).
pub(crate) enum OwnerMessage {
    /// A delivery along a crossing edge: a call nobody waits on. It carries what a call carries but the reply (P-058 W3).
    Deliver(Box<SentUnit>),
    /// `due`: sent by a due tick's firing, which stays open until this firing on the receiver ends. `context` is the sender's,
    /// in the session that armed the rows (`None` for the program session).
    Tick { trait_name: String, tick: String, rows: Vec<(String, String)>, due: bool, context: Arc<super::viewer_dispatch::RunContext> },
    /// A host's answer to a keyed ask one of this owner's rows made, run by the sink that booked the ask.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Completion(OwnerCompletion),
    /// One unit of a viewer's dispatch on state this owner runs: stepped here and replied to its caller, who waits.
    Call(Box<super::dispatch_run::CalledUnit>, OwnerCall),
    /// One tick a tick pass found due (P-058 L4): fired over its trait's rows in the program session, as a message of
    /// its own. The one door of every due tick: the timer's and a host's own pass alike; a pass that wants what the
    /// tick moved waits on `waiter`.
    DueTick { trait_name: String, tick: String, waiter: Option<Box<DueWaiter>>, asked_by_host: Option<u64>, context: Arc<super::viewer_dispatch::RunContext> },
    /// The rest of a cascade this owner's turn yielded (P5-1b): at the front of its mailbox, never refused by the bound.
    /// The ask is the one its message was admitted for ([`OwnerMessage::for_ask`]): every later piece of that message
    /// is admitted as its first was.
    Continue(Box<YieldedTurn>, Option<super::process_drive::AskId>),
    /// The end of a session this scheduler runs (EXEC-DIST-9): run in the owner's turn, never refused by the bound.
    /// `ended` is told once it has run, for a host's thread that waits on it (P-058 L8).
    EndSession { session: String, ended: Option<super::call::Callee<()>>, context: Arc<super::viewer_dispatch::RunContext> },
    /// A viewer's dispatch begun off the scheduler threads (P-058 P5-3), run as its session's message; its caller waits.
    Dispatch(Box<super::viewer_dispatch::ViewerMessage>),
    /// A store ask's driver pass, the first message of its frame (EXEC-STORE-4): every completion of the frame's asks
    /// runs after it has ended.
    Pass(Box<super::store_park::DriverPass>),
    /// A host's raw run (a start, or the resume of a run parked without holding its process) waiting for its process to
    /// be free (EXEC-CONC-2): it runs as the process's message, and a run it starts takes its process's hold as a host's
    /// raw start does (P-058 W19b-3, one queue).
    HostRun { work: HostWork, context: Arc<super::viewer_dispatch::RunContext>, kind: MessageKind, origin: Origin },
    /// The continuation of a viewer's dispatch that has run and landed, run with its answer as its process's message.
    Answer { answer: Box<super::viewer_dispatch::AnswerContinuation>, context: Arc<super::viewer_dispatch::RunContext> },
    /// The end of one process by `proc/submit` `drop`: its last message.
    Drop { id: ProcessId, done: Box<dyn FnOnce(Result<(), ProcFailure>) + Send> },
}

/// What a host's raw run does once its process's mailbox runs it: it is handed the turn of the mailbox message that runs
/// it, so a run it starts takes the process's hold as a host's raw start does.
pub type HostWork = Box<dyn for<'k> FnOnce(&crate::kernel::Turn<'k>) + Send>;

/// One delivery an owner sent another along a crossing edge (EXEC-CONC-11): the popped delivery, and what its sender steps
/// in, as a call carries it, so the receiver steps it for the same viewer, as the same user, at the same instant, and
/// goes on from the sender's loop counters (EXEC-QUEUE-4). The sender's own run goes on without it.
pub(crate) struct SentUnit {
    pub(in crate::kernel) item: CascadeItem,
    /// The `(trait, row)` the sender resolved the delivery's key to (P-058 L6): the instance a hold postpones it for.
    pub(in crate::kernel) at: Option<Box<(String, String)>>,
    /// The sender's visits when it sent; the receiver's run continues from them.
    pub(in crate::kernel) visited: orbital_core_eval::util::visit_key::DispatchVisits,
    /// The sender's settle-pass step count when it sent, and its dispatch's path memory (a shared prefix, never a copy of
    /// the logs): the receiver's `@prevEvents` and `@prevStates` and its delivery count go on from them (EXEC-QUEUE-5).
    pub(in crate::kernel) steps: usize,
    pub(in crate::kernel) memory: crate::dispatch_memory::DispatchMemory,
    /// What the sender steps in: its viewer, host scope, step, seam, identity, stamp and locale.
    pub(in crate::kernel) context: Arc<super::viewer_dispatch::RunContext>,
    /// The sender's delivery chain, open from the send until the receiver's run ends (EXEC-INBOUND-1).
    pub(in crate::kernel) ticket: Option<super::mount_barrier::LineageTicket>,
}

impl SentUnit {
    pub(crate) fn trait_name(&self) -> &str {
        &self.item.trait_name
    }

    pub(crate) fn event(&self) -> &str {
        &self.item.event
    }

    pub(crate) fn row(&self) -> &str {
        self.item.row.as_deref().unwrap_or_default()
    }

    /// A delivery of `event` to `trait_name`'s `row` that no run sent: what a `proc/submit` post puts in a mailbox.
    pub(crate) fn posted(trait_name: &str, row: &str, event: &str, payload: Value, delivery: Value) -> Self {
        Self::posted_to(trait_name, Some(row), event, payload, delivery, Arc::new(super::viewer_dispatch::RunContext::detached()))
    }

    /// [`Self::posted`] for a process with or without a row, run in `context`: the program's and a session's get no row.
    pub(crate) fn posted_to(trait_name: &str, row: Option<&str>, event: &str, payload: Value, delivery: Value, context: Arc<super::viewer_dispatch::RunContext>) -> Self {
        let shared = Arc::new(payload);
        let item = CascadeItem {
            trait_name: trait_name.to_string(),
            event: event.to_string(),
            payload: Arc::clone(&shared),
            payload_digest: None,
            delivery: Arc::new(delivery),
            source_payload: shared,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: row.map(str::to_string),
            asker: None,
            asker_row: None,
            own: false,
        };
        let at = row.map(|row| Box::new((trait_name.to_string(), row.to_string())));
        SentUnit { item, at, visited: Default::default(), steps: 0, memory: Default::default(), context, ticket: None }
    }

    /// A delivery of `trait_name` held at `row`, sent by no run, for a test of what a mailbox lets run.
    #[cfg(test)]
    pub(crate) fn resting_at(trait_name: &str, row: &str) -> Self {
        let null = Arc::new(Value::Null);
        let item = CascadeItem {
            trait_name: trait_name.to_string(),
            event: "WORK".to_string(),
            payload: Arc::clone(&null),
            payload_digest: None,
            delivery: Arc::clone(&null),
            source_payload: null,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: Some(row.to_string()),
            asker: None,
            asker_row: None,
            own: false,
        };
        SentUnit { item, at: Some(Box::new((trait_name.to_string(), row.to_string()))), visited: Default::default(), steps: 0, memory: Default::default(), context: Arc::default(), ticket: None }
    }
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
    pub(crate) held: Option<super::process_drive::Held>,
    /// `<trait>:<event>` of the message that began the cascade, or `store-pass:<key>`: its schedule point's tail.
    pub(crate) what: String,
    /// The cascade is a viewer's dispatch sent to its session's owner (P5-3): its turns run as its first did.
    pub(crate) viewer: bool,
    /// The cascade is a host's answer's route (P-058 L3): it runs whole, as the answer did before it could park, whatever
    /// becomes of its session meanwhile; that session's end waits for it.
    pub(crate) completion: bool,
    /// The session's turn its dispatch keeps while it is parked on a store call (P5-4, owner 2026-11-30, Q1): given
    /// back when its rest runs.
    pub(crate) session_turn: Option<SessionCallTurn>,
    /// Its rest reached a mailbox after its session ended ([`RuntimeKernel::end_abandoned`]): what is left only ends the
    /// frames of the store calls it had open, once each has its reply, as the dispatch would have.
    pub(crate) abandoned: bool,
    /// Set when the reply its dispatch was parked on landed: the turn is a resume.
    pub(crate) resume: Option<Resume>,
    /// The host's replies to the asks its turn parked on, answered on the I/O pool (S9, one way to wait).
    pub(crate) asked: Option<Asked>,
    /// When it was parked on its call, by the kernel's monotonic clock; 0 when it never was.
    pub(crate) parked_ns: u64,
    /// The works of the turn that parked or yielded it, which its rest's turn takes again (EXEC-CONC-14).
    pub(crate) origin: Origin,
}

/// The later work of a parked turn: the answers so far, how many are still out (the starter counts as one until
/// [`LaterJoin::close`]), and what takes the turn back when the last lands.
struct LaterAnswers {
    left: usize,
    replies: Vec<crate::resumable::IoReply>,
    closed: Option<(HostParked, TurnBack)>,
    /// Kept until the last answer lands: what the later work posts for this ask is admitted while it is here.
    answering: Option<HostAnswering>,
    /// Dropped last: a calling-thread drain waits until the turn is back or gone.
    landing: LandingHold,
    /// The holder let the turn go before [`LaterJoin::close`] stored it.
    ended: bool,
}

/// The turn of a join, held by whoever may end it while its later work runs: dropped, the turn ends unresumed
/// ([`HostParked`]'s drop). Weak, so later work that drops its `done` uncalled still ends the turn.
#[derive(Default)]
pub(crate) struct LaterParked(std::sync::Weak<orbital_core_base::sync::Mutex<LaterAnswers>>);

impl Drop for LaterParked {
    fn drop(&mut self) {
        let Some(waiting) = self.0.upgrade() else { return };
        let (closed, landing) = {
            let mut answers = waiting.lock();
            answers.ended = true;
            (answers.closed.take(), answers.landing.take())
        };
        drop(closed);
        drop(landing);
    }
}

type TurnBack = Box<dyn FnOnce(HostParked, Vec<crate::resumable::IoReply>) + Send>;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
type LandingHold = Option<super::scheduler::here::Landing>;

/// No other thread lands an answer here, so no drain waits for one.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
type LandingHold = Option<std::convert::Infallible>;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn landing_on(pool: &OwnerPool) -> LandingHold {
    pool.runner().and_then(|runner| super::scheduler::here::Landing::on(runner, |runner| runner.here_queue()))
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn landing_on(_: &OwnerPool) -> LandingHold {
    None
}

/// The one join of a parked turn's later work, held by its starter: it starts work as it walks the batch and closes once
/// it has handed out every run, so no thread waits (G-ORBITAL-CORE-366). Dropped unclosed, the turn ends unresumed.
pub(crate) struct LaterJoin {
    pub(crate) parked: HostParked,
    waiting: Arc<orbital_core_base::sync::Mutex<LaterAnswers>>,
}

impl LaterAnswers {
    /// True when this was the last answer of a closed join, which gave the turn back.
    fn land(waiting: &orbital_core_base::sync::Mutex<LaterAnswers>, reply: Option<crate::resumable::IoReply>) -> bool {
        let (finished, settled) = {
            let mut answers = waiting.lock();
            answers.replies.extend(reply);
            answers.left -= 1;
            // Only the starter is left: no later work is out, so no drain waits for one.
            let settled = if answers.left == 1 && answers.closed.is_none() { answers.landing.take() } else { None };
            let finished = (answers.left == 0).then(|| (answers.closed.take(), std::mem::take(&mut answers.replies), answers.landing.take(), answers.answering.take()));
            (finished, settled)
        };
        drop(settled);
        let Some((Some((parked, then)), replies, landing, answering)) = finished else { return false };
        then(parked, replies);
        drop(answering);
        drop(landing);
        true
    }
}

impl LaterJoin {
    /// Start `later`; false when the turn holds no driver to start it on, so it can only be dropped.
    pub(crate) fn start(&mut self, kernel: &RuntimeKernel, later: &[crate::resumable::PendingRequest]) -> bool {
        let Some(held) = self.parked.turn.as_mut().and_then(|turn| turn.held.take()) else { return false };
        let unawaited = {
            let mut answers = self.waiting.lock();
            answers.left += later.len();
            if answers.answering.is_none() {
                let (pool, process, ask) = (Arc::clone(&self.parked.pool), self.parked.who.clone(), self.parked.asked.ask());
                pool.procs.with_or_new(&process, |proc| proc.answering.push(ask));
                answers.answering = Some(HostAnswering { pool, process, ask });
            }
            !later.is_empty() && answers.landing.is_none()
        };
        // Held before the work starts, so no drain reads the pool Idle while it is out. No answer of `later` has landed yet.
        if unawaited {
            let landing = landing_on(&self.parked.pool);
            self.waiting.lock().landing = landing;
        }
        let (waiting, lands) = (Arc::clone(&self.waiting), Arc::downgrade(&self.parked.pool));
        let landed: Arc<dyn Fn(crate::resumable::IoReply) + Send + Sync> = Arc::new(move |reply| {
            if !LaterAnswers::land(&waiting, Some(reply)) {
                return;
            }
            // Landed from another thread, a calling-thread queue has nothing else to run the turn it resumed.
            if let Some(pool) = lands.upgrade().filter(|pool| !pool.threads()) {
                let _ = pool.with_here_queue(super::scheduler::here::HereQueue::settle);
            }
        });
        held.start_later(kernel, later, &self.parked.asked, &landed);
        if let Some(turn) = self.parked.turn.as_mut() {
            turn.held = Some(held);
        }
        true
    }

    pub(crate) fn parked_hold(&self) -> LaterParked {
        LaterParked(Arc::downgrade(&self.waiting))
    }

    /// Replies to asks the starter had answered itself.
    pub(crate) fn answered(&self, replies: Vec<crate::resumable::IoReply>) {
        self.waiting.lock().replies.extend(replies);
    }

    /// No more to start: `then` takes the turn back with every reply once the last later work has landed, at once when it has.
    pub(crate) fn close(self, then: impl FnOnce(HostParked, Vec<crate::resumable::IoReply>) + Send + 'static) {
        let Self { parked, waiting } = self;
        let unheld = {
            let mut answers = waiting.lock();
            if answers.ended {
                Some((parked, then))
            } else {
                answers.closed = Some((parked, Box::new(then) as TurnBack));
                None
            }
        };
        drop(unheld);
        // No drain here: the starter runs or drives the queue, and concludes before later mail runs.
        LaterAnswers::land(&waiting, None);
    }
}

/// Walk `runs` for the parked turn on its own thread: later work is started, the rest answered in place, in ask order.
fn join_later(kernel: &RuntimeKernel, parked: HostParked, runs: &[AskRun], answering: HostAnswering) {
    let mut join = parked.join_with(Some(answering));
    for run in runs {
        match run {
            AskRun::Later(later) => {
                if !join.start(kernel, later) {
                    return;
                }
            }
            AskRun::Answered(now) => {
                let HostParked { pool, turn, asked, .. } = &mut join.parked;
                let Some(turn) = turn.as_mut() else { return };
                let Some(held) = turn.held.as_mut() else { return };
                match contained(|| held.answer_asks(kernel, &turn.continuation, now, asked.ask(), pool.id())) {
                    Ok(replies) => join.answered(replies),
                    Err(crash) => {
                        let LaterJoin { parked, waiting } = join;
                        let answering = waiting.lock().answering.take();
                        drop(answering);
                        parked.resume_with(Err(crash));
                        return;
                    }
                }
            }
        }
    }
    join.close(HostParked::answer);
}

/// Which thread answers the asks of a turn [`RuntimeKernel::park_on_host_asks`] parked.
pub(crate) enum AnswerOn {
    /// The bounded I/O pool: a scheduler thread answers no I/O ask itself.
    IoPool,
    /// The turn's own thread, which a calling-thread turn answers its asks on.
    ThisThread,
}

/// What the I/O pool brought back for a turn parked on host asks: the replies, or why answering them crashed. Its
/// process admits nothing but this turn's rest until the rest runs (`AskingHold`).
pub(crate) struct Asked {
    pub(crate) replies: Result<Vec<crate::resumable::IoReply>, String>,
    _hold: Option<AskingHold>,
}

impl Asked {
    /// Whether this rest is the turn that holds its process while asking.
    fn holds(&self) -> bool {
        self._hold.is_some()
    }
}

/// A turn parked on asks its host answers: its process counts it as asking until [`Self::answer`] sends it its rest.
/// Dropped unanswered, the turn is mailed back abandoned, so its process ends it as one of its own messages.
pub(crate) struct HostParked {
    pool: Arc<OwnerPool>,
    who: ProcessId,
    /// Taken by the answer; still here on drop, it is the abandoned turn.
    pub(crate) turn: Option<YieldedTurn>,
    hold: Option<AskingHold>,
    for_ask: Option<super::process_drive::AskId>,
    /// The parked turn's own ask identity, under which its later work runs.
    asked: super::process_drive::Answering,
    asker: Option<AskerEntry>,
}

impl HostParked {
    /// The host's `replies`: the turn goes to the front of its process's mailbox, where its rest resumes with them.
    pub(crate) fn answer(self, replies: Vec<crate::resumable::IoReply>) {
        self.resume_with(Ok(replies));
    }

    /// The replies, or why answering them crashed.
    fn resume_with(mut self, replies: Result<Vec<crate::resumable::IoReply>, String>) {
        let Some(mut turn) = self.turn.take() else { return };
        drop(self.asker.take());
        turn.asked = Some(Asked { replies, _hold: self.hold.take() });
        self.pool.send_front(self.who.clone(), Box::new(turn), self.for_ask, Deposit::Front);
    }

    pub(crate) fn holds_process(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.continuation.holds_process())
    }

    pub(crate) fn join(self) -> LaterJoin {
        self.join_with(None)
    }

    fn join_with(self, answering: Option<HostAnswering>) -> LaterJoin {
        let waiting = Arc::new(orbital_core_base::sync::Mutex::new(LaterAnswers { left: 1, replies: Vec::new(), closed: None, answering, landing: None, ended: false }));
        LaterJoin { parked: self, waiting }
    }
}

impl Drop for HostParked {
    fn drop(&mut self) {
        let Some(mut turn) = self.turn.take() else { return };
        // With the kernel or its runner gone nothing runs the mailbox: the turn drops here.
        if self.pool.program.upgrade().is_none() || self.pool.runner().is_none() {
            return;
        }
        turn.abandoned = true;
        // Ahead of ordinary mail, an end of its session included; `hold` drops after this, so nothing runs in between.
        self.pool.send_front(self.who.clone(), Box::new(turn), self.for_ask, Deposit::Front);
    }
}

/// A process whose turn waits on host asks: its mailbox runs no other message, a call included, since that turn waits on
/// nobody's caller and its step is not over (EXEC-CONC-1).
pub(crate) struct AskingHold {
    pool: Arc<OwnerPool>,
    process: ProcessId,
}

impl Drop for AskingHold {
    fn drop(&mut self) {
        {
            self.pool.procs.with(&self.process, |proc| proc.asking = proc.asking.saturating_sub(1));
            self.pool.procs.retire(&self.process);
        }
        self.pool.wake_process(&self.process);
        self.pool.ring_host();
    }
}

/// When a parked dispatch's reply landed, read when its resume begins.
pub(crate) struct Resume {
    landed_ns: u64,
}

/// A pool's park and resume running totals (P-058 park cost); atomics only.
#[derive(Default)]
struct ParkCounts {
    resumes: std::sync::atomic::AtomicU64,
    resume_wait_us: std::sync::atomic::AtomicU64,
    resume_wait_max_us: std::sync::atomic::AtomicU64,
    on_store_calls: std::sync::atomic::AtomicU64,
    on_owner_calls: std::sync::atomic::AtomicU64,
    /// Turns parked while the I/O pool answered their host asks (S9).
    on_host_asks: std::sync::atomic::AtomicU64,
    viewer_dispatches: std::sync::atomic::AtomicU64,
    /// Resumes that found the call they were parked on still unanswered.
    not_ready: std::sync::atomic::AtomicU64,
    run_in_turn: std::sync::atomic::AtomicU64,
    /// Resumes a landed reply handed to the run-next slot of the scheduler thread that landed it.
    run_next: std::sync::atomic::AtomicU64,
    session_turn_wakes: std::sync::atomic::AtomicU64,
    /// A store call's driver pass, from being sent to starting.
    store_call_pass_queue: super::scheduler::Timing,
    /// Each turn of a store call's driver pass, its first and the rest it yielded.
    store_call_pass_run: super::scheduler::Timing,
}

impl ParkCounts {
    fn note(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn resumed(&self, resume: &Resume) {
        let waited_us = super::scheduler::clock_ns().saturating_sub(resume.landed_ns) / 1_000;
        Self::note(&self.resumes);
        self.resume_wait_us.fetch_add(waited_us, std::sync::atomic::Ordering::Relaxed);
        self.resume_wait_max_us.fetch_max(waited_us, std::sync::atomic::Ordering::Relaxed);
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let count = |counter: &std::sync::atomic::AtomicU64| usize::try_from(counter.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        let mut rows = vec![
            ("parkResumes", count(&self.resumes)),
            ("parkResumeWaitUs", count(&self.resume_wait_us)),
            ("parkResumeWaitMaxUs", count(&self.resume_wait_max_us)),
            ("parksOnStoreCalls", count(&self.on_store_calls)),
            ("parksOnOwnerCalls", count(&self.on_owner_calls)),
            ("parksOnHostAsks", count(&self.on_host_asks)),
            ("viewerDispatchesRun", count(&self.viewer_dispatches)),
            ("parkResumesNotReady", count(&self.not_ready)),
            ("resumesRunInTurn", count(&self.run_in_turn)),
            ("resumesRunNext", count(&self.run_next)),
            ("sessionTurnWakes", count(&self.session_turn_wakes)),
        ];
        rows.extend(self.store_call_pass_queue.rows(["storeCallPassQueueUs", "storeCallPassQueueCount", "storeCallPassQueueMaxUs"]));
        rows.extend(self.store_call_pass_run.rows(["storeCallPassRunUs", "storeCallPassRunCount", "storeCallPassRunMaxUs"]));
        rows
    }
}

impl YieldedTurn {
    /// Whether this is the rest of a parked dispatch whose reply has landed.
    fn resumes(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Continue(turn, _) if turn.resume.is_some())
    }
}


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
            Err(other) => Err(other.into_kernel()),
            Ok(_) => self.replied.lock().take().ok_or_else(|| KernelError::Internal("the called unit ended without a reply".to_string())),
        };
        self.call.answer(answer);
    }

    /// `<trait>:<event>` of the unit called.
    pub(crate) fn what(&self) -> &str {
        self.call.callee.slot().what()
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
    /// It crashed more than `supervise::MAX_RESTARTS` times within `supervise::RESTART_WINDOW` (EXEC-TICK-10): it is not
    /// sent again.
    GivenUp,
    /// The asking turn is part of what the tick's open firing waits on: nothing is sent (EXEC-CONC-14).
    SelfWait,
}

/// The due ticks sent to the program's mailbox (P-058 L4), each from its send until its dispatch ends, and the firings
/// not sent.
#[derive(Default)]
struct DueTicks {
    book: orbital_core_base::sync::Mutex<DueTickBook>,
    /// Whether `book.held_back` holds any tick: read on every message's end without the book's lock.
    any_held_back: std::sync::atomic::AtomicBool,
    coalesced: std::sync::atomic::AtomicU64,
    refused: std::sync::atomic::AtomicU64,
    ticks_given_up: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct DueTickBook {
    /// Each `(trait, tick)` queued or running, with how many of its firing's chains have not ended: the program's own and
    /// one per process its firing sent rows to.
    open: std::collections::HashMap<(String, String), usize>,
    /// The tick whose dispatch a yielded or parked rest goes on, by that dispatch's id, and whether it is a sent part.
    rests: std::collections::HashMap<u64, ((String, String), bool)>,
    /// The recent crashes of each tick, oldest first (Erlang's restart intensity, [`over_intensity`]).
    crashes: std::collections::HashMap<Restarted, VecDeque<orbital_core_base::time_util::Instant>>,
    /// What crashed past the limit: never sent again.
    given_up: std::collections::HashSet<Restarted>,
    /// The ticks a full mailbox refused: their due rows name no wake until the mailbox takes a message off.
    held_back: std::collections::HashSet<(String, String)>,
    /// The delivery chain whose dispatch last moved each `(trait, tick)`'s trait into a state the tick waits on: its
    /// firings are that chain's work (EXEC-INBOUND-1).
    armed: std::collections::HashMap<(String, String), std::sync::Weak<super::mount_barrier::MountLineage>>,
    /// The asked passes' firings queued behind each open one, mailed one at a time as it ends.
    next: std::collections::HashMap<(String, String), VecDeque<OwnerMessage>>,
}

/// How a posted due tick is waited on.
struct WaitedTick {
    lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    for_ask: Option<super::process_drive::AskId>,
    asked_by_host: Option<u64>,
    report: bool,
    origin: Origin,
}

/// What a chain's end left of its tick's firing.
enum FiringStep {
    Open,
    Done,
    /// The firing ended and this queued one is now the open one: the caller mails it, off the book's lock.
    Next(OwnerMessage),
}

impl DueTickBook {
    /// One chain of `tick`'s firing ended; with its last, a queued firing opens, else the tick may fire again.
    fn chain_ended(&mut self, tick: &(String, String)) -> FiringStep {
        let Some(chains) = self.open.get_mut(tick) else { return FiringStep::Open };
        *chains = chains.saturating_sub(1);
        if *chains > 0 {
            return FiringStep::Open;
        }
        if let Some(next) = self.next.get_mut(tick).and_then(VecDeque::pop_front) {
            *chains = 1;
            return FiringStep::Next(next);
        }
        self.next.remove(tick);
        self.open.remove(tick);
        FiringStep::Done
    }
}

/// One chain of a due tick's firing: the program's (`part` false) or one it sent a process.
struct Firing {
    tick: (String, String),
    /// The rest of the chain's dispatch this message resumes.
    resumed: Option<u64>,
    part: bool,
}

/// What a pool re-sends after a crash: a program's due tick.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Restarted {
    Tick(String, String),
}

/// Record a crash of something a pool sends again, and answer whether it has now crashed more than
/// `supervise::MAX_RESTARTS` times within `supervise::RESTART_WINDOW`, the limit a supervised thread is given up at.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn over_intensity(crashes: &mut VecDeque<orbital_core_base::time_util::Instant>) -> bool {
    use crate::os_host::supervise::{MAX_RESTARTS, RESTART_WINDOW};
    let now = orbital_core_base::time_util::instant_now();
    crashes.push_back(now);
    while crashes.front().is_some_and(|at| now.duration_since(*at) > RESTART_WINDOW) {
        crashes.pop_front();
    }
    crashes.len() > MAX_RESTARTS
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn over_intensity(_crashes: &mut VecDeque<orbital_core_base::time_util::Instant>) -> bool {
    false
}

impl DueTicks {
    /// `what` crashed: `true` when that was once too often and it is given up on.
    fn crashed(&self, what: &Restarted) -> bool {
        let mut book = self.book.lock();
        let book = &mut *book;
        if !over_intensity(book.crashes.entry(what.clone()).or_default()) {
            return false;
        }
        book.crashes.remove(what);
        book.given_up.insert(what.clone());
        self.ticks_given_up.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    fn is_given_up(&self, what: &Restarted) -> bool {
        self.book.lock().given_up.contains(what)
    }

    /// The chain of a due tick's firing `message`, about to run, starts or goes on.
    fn of(&self, message: &OwnerMessage) -> Option<Firing> {
        match message {
            OwnerMessage::DueTick { trait_name, tick, .. } => Some(Firing { tick: (trait_name.clone(), tick.clone()), resumed: None, part: false }),
            OwnerMessage::Tick { trait_name, tick, due: true, .. } => Some(Firing { tick: (trait_name.clone(), tick.clone()), resumed: None, part: true }),
            OwnerMessage::Continue(turn, _) => {
                let id = turn.continuation.dispatch_id();
                self.book.lock().rests.get(&id).map(|(tick, part)| Firing { tick: tick.clone(), resumed: Some(id), part: *part })
            }
            _ => None,
        }
    }

    /// A chain of `firing` was sent to another process.
    fn part_sent(&self, tick: &(String, String)) {
        *self.book.lock().open.entry(tick.clone()).or_default() += 1;
    }

    /// Book `tick` open for a host that hands it to another kernel to run: false while its last firing is still open.
    fn hand_out(&self, tick: (String, String)) -> bool {
        let mut book = self.book.lock();
        if book.open.contains_key(&tick) {
            return false;
        }
        book.open.insert(tick, 1);
        true
    }

    /// The firing [`Self::hand_out`] booked has ended.
    fn handed_back(&self, tick: &(String, String)) -> FiringStep {
        let mut book = self.book.lock();
        if let Some(chains) = book.open.get_mut(tick) {
            *chains = 1;
        }
        book.chain_ended(tick)
    }

    /// A chain of `firing`'s message ended: it goes on as the rest `rest` names, or it ended, and with its last chain the
    /// tick may be sent again.
    fn ended(&self, firing: Option<Firing>, rest: Option<u64>) -> FiringStep {
        let Some(Firing { tick, resumed, part }) = firing else { return FiringStep::Open };
        let mut book = self.book.lock();
        if let Some(id) = resumed {
            book.rests.remove(&id);
        }
        match rest {
            Some(id) => {
                book.rests.insert(id, (tick, part));
                FiringStep::Open
            }
            None => book.chain_ended(&tick),
        }
    }

    /// Whether `tick` fires now: not while a firing of it is open, after it was given up, or while a full mailbox holds it back.
    fn is_held(&self, tick: &(String, String)) -> bool {
        let book = self.book.lock();
        book.open.contains_key(tick) || book.given_up.contains(&Restarted::Tick(tick.0.clone(), tick.1.clone())) || book.held_back.contains(tick)
    }

    /// The mailbox took a message off: a tick it held back may fire again. Answers whether one was held back.
    fn release_held_back(&self) -> bool {
        if !self.any_held_back.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return false;
        }
        self.book.lock().held_back.clear();
        true
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let count = |counter: &std::sync::atomic::AtomicU64| usize::try_from(counter.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        vec![("dueTicksOpen", self.book.lock().open.len()), ("dueTicksCoalesced", count(&self.coalesced)), ("dueTicksRefused", count(&self.refused))]
    }
}

/// The most messages one owner's or one store call's mailbox holds waiting (owner 2026-11-30 night: a bound with a
/// refusal, never unbounded growth). A box ramp's busiest mailbox took 33,622 turns over six ramps; a mailbox this deep is
/// minutes of backlog at the measured turn cost and tens of megabytes held, a program that is no longer keeping up.
pub(crate) const MAILBOX_BOUND: usize = 65_536;

/// The viewer a host's program dispatches are booked under ([`RuntimeKernel::send_program_dispatch`]): no session is
/// named by an empty id, so they wait only on each other.
const PROGRAM_DISPATCHES: &str = "";

/// The parks a pool keeps named for its report: enough for one dispatch's chain of calls.
const PARK_LOG: usize = 64;

const WAIT_CYCLE: &str = "a message reached a process that waits for work the message is part of (EXEC-CONC-14)";

/// Run one mailbox message (owner 2026-11-30 night, R3) or one dispatch in place (owner 2026-12-01), a panic in it caught
/// and answered with its cause.
pub(crate) fn contained<R>(work: impl FnOnce() -> R) -> Result<R, String> {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|cause| {
            cause
                .downcast_ref::<&str>()
                .map(|text| (*text).to_string())
                .or_else(|| cause.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a panic with no message".to_string())
        })
    }
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    {
        Ok(work())
    }
}

/// The slot a session's end answers on, and the callee the end's message carries.
fn end_session_call(session: &str) -> (Arc<super::call::CallSlot<()>>, super::call::Callee<()>) {
    let slot = Arc::new(super::call::CallSlot::new(format!("end of session {session}"), None));
    let callee = super::call::Callee::new(Arc::clone(&slot), format!("session {session}'s end never ran: its owner ended first"), format!("session {session}'s end crashed"));
    (slot, callee)
}

/// The failure a call's caller gets when its message is refused by a full mailbox.
fn refused_text() -> String {
    format!("the owner's mailbox is full ({MAILBOX_BOUND} messages waiting): the call was refused")
}

impl OwnerMessage {
    /// Whether this message is a store ask's own work (G-ORBITAL-CORE-339): its driver pass, or the rest of a turn whose
    /// cascade ends in a frame. The rule follows the message, whatever process holds it.
    fn runs_frame(&self) -> bool {
        match self {
            OwnerMessage::Pass(_) => true,
            OwnerMessage::Continue(turn, _) => turn.held.as_ref().is_some_and(super::process_drive::Held::runs_frame),
            _ => false,
        }
    }

    /// The viewer session this message works for (G-CROSS-1074): its sender's, so the session is not freed while the
    /// message waits. `None` for the program session and for messages that carry no sender context.
    fn requesting_session(&self) -> Option<&str> {
        match self {
            OwnerMessage::Deliver(unit) => unit.context.session(),
            OwnerMessage::Tick { context, .. } | OwnerMessage::DueTick { context, .. } | OwnerMessage::HostRun { context, .. } | OwnerMessage::Answer { context, .. } => context.session(),
            OwnerMessage::Completion(completion) => completion.context.session(),
            _ => None,
        }
    }

    /// The schedule point that records this message's start on the process `id` (P-058 recorded schedule).
    fn point_in(&self, id: &ProcessId) -> String {
        self.recorded(id, true).point()
    }

    /// This message as the process `id` records it (G-CROSS-993): the one source of its schedule point.
    fn recorded(&self, id: &ProcessId, recording: bool) -> super::process::RecordedEntry {
        let named = |message: super::process::RecordedMessage, trait_name: &str, event: Option<&str>, tick: Option<&str>| super::process::RecordedEntry {
            trait_name: Some(trait_name.to_string()),
            event: event.map(str::to_string),
            tick: tick.map(str::to_string),
            ..super::process::RecordedEntry::of(id.spelled(), message)
        };
        let keyed = |message: super::process::RecordedMessage, key: &str| super::process::RecordedEntry { key: Some(key.to_string()), ..super::process::RecordedEntry::of(id.spelled(), message) };
        match self {
            OwnerMessage::Deliver(sent) => named(super::process::RecordedMessage::Deliver, sent.trait_name(), Some(sent.event()), None),
            OwnerMessage::Tick { trait_name, tick, .. } => named(super::process::RecordedMessage::Tick, trait_name, None, Some(tick)),
            OwnerMessage::Completion(completion) => super::process::RecordedEntry { completion: Some(completion.kind.as_str()), ..keyed(super::process::RecordedMessage::Completion, &completion.key) },
            OwnerMessage::Call(unit, _) => named(super::process::RecordedMessage::Call, unit.trait_name(), Some(unit.event()), None),
            OwnerMessage::DueTick { trait_name, tick, .. } => named(super::process::RecordedMessage::DueTick, trait_name, None, Some(tick)),
            OwnerMessage::Continue(turn, _) => keyed(super::process::RecordedMessage::Continue, &turn.what),
            OwnerMessage::EndSession { session, .. } => keyed(super::process::RecordedMessage::EndSession, session),
            OwnerMessage::Dispatch(message) => {
                use super::viewer_dispatch::DispatchNameRef as Name;
                let base = super::process::RecordedEntry::of(id.spelled(), super::process::RecordedMessage::Dispatch);
                // A dispatch's point names no trait or event: with nothing recording, its names are not copied out.
                if !recording {
                    return base;
                }
                match message.dispatch.start.name() {
                    Name::Event { trait_name, event } => named(super::process::RecordedMessage::Dispatch, trait_name, Some(event), None),
                    Name::Tick { trait_name, tick } => named(super::process::RecordedMessage::Dispatch, trait_name, Some(&orbital_core_base::bus_event::tick_event_key(tick)), None),
                    Name::Each { event } => super::process::RecordedEntry { event: Some(event.to_string()), ..base },
                    Name::Announce { route } => super::process::RecordedEntry { event: Some("$MOUNT".to_string()), route: Some(route.to_string()), ..base },
                    Name::Mount { route } => super::process::RecordedEntry { route: Some(route.to_string()), key: Some("mount".to_string()), ..base },
                    Name::Seeds => super::process::RecordedEntry { key: Some("seeds".to_string()), ..base },
                    Name::Kernel(entry) => super::process::RecordedEntry { key: Some(entry.as_str().to_string()), ..base },
                }
            }
            OwnerMessage::Pass(pass) => keyed(super::process::RecordedMessage::Pass, pass.call.key()),
            OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } => super::process::RecordedEntry::of(id.spelled(), super::process::RecordedMessage::HostRun),
            OwnerMessage::Drop { id: dropped, .. } => keyed(super::process::RecordedMessage::Drop, &dropped.spelled()),
        }
    }

    /// Whether running this message records an entry: the kernel's own rest of a recorded one does not, a replay makes its own.
    fn records(&self) -> bool {
        !matches!(self, OwnerMessage::Answer { .. } | OwnerMessage::HostRun { kind: MessageKind::Resume, .. })
    }

    /// The host ask that waits on this message, when it was sent by the thread answering one (EXEC-CONC-1).
    fn for_ask(&self) -> Option<super::process_drive::AskId> {
        match self {
            OwnerMessage::Dispatch(message) => message.dispatch.for_ask,
            OwnerMessage::Answer { answer, .. } => answer.for_ask,
            OwnerMessage::Continue(_, for_ask) => *for_ask,
            OwnerMessage::DueTick { waiter: Some(waiter), .. } => waiter.for_ask,
            _ => None,
        }
    }

    /// The works this message is part of (EXEC-CONC-14). A frame's completion gets its works from the store call.
    fn origin(&self) -> Origin {
        match self {
            OwnerMessage::Call(_, call) => call.from.clone(),
            OwnerMessage::Dispatch(message) => message.dispatch.origin.clone(),
            OwnerMessage::Continue(turn, _) => turn.origin.clone(),
            OwnerMessage::DueTick { trait_name, tick, waiter, .. } => waiter.as_ref().map_or_else(Origin::root, |waiter| waiter.origin.clone()).also(Work::Tick(trait_name.clone(), tick.clone())),
            OwnerMessage::Tick { trait_name, tick, due: true, .. } => Origin::root().also(Work::Tick(trait_name.clone(), tick.clone())),
            OwnerMessage::Pass(pass) => pass.origin.clone(),
            OwnerMessage::Answer { answer, .. } => answer.origin.clone(),
            OwnerMessage::HostRun { origin, .. } => origin.clone(),
            OwnerMessage::Tick { due: false, .. } | OwnerMessage::Completion(_) | OwnerMessage::Deliver(_) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } => Origin::root(),
        }
    }

    /// Whether a wait cycle can refuse this message: the others are waited on by nobody, or are their process's own.
    fn refusable(&self) -> bool {
        match self {
            OwnerMessage::Dispatch(_) | OwnerMessage::Call(..) | OwnerMessage::Pass(_) | OwnerMessage::Completion(_) | OwnerMessage::Answer { .. } | OwnerMessage::HostRun { .. } => true,
            OwnerMessage::DueTick { waiter, .. } => waiter.is_some(),
            OwnerMessage::Tick { due, .. } => *due,
            OwnerMessage::Deliver(_) | OwnerMessage::Continue(..) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } => false,
        }
    }

    /// The session whose state this message steps (EXEC-DIST-9): a message of an ended session is dropped unrun; a host
    /// waiting on a viewer's dispatch hears `SESSION_ENDED` (EXEC-DIST-19), any other waiter `Down::Ended`. A host's answer's route runs whole whatever became of its session, so
    /// a completion and its rest name none. A viewer's dispatch still queued when its session's end is asked is dropped
    /// with the rest of the session's queue (owner 2026-12-01); a mount revives the session when it is admitted, before it
    /// is sent.
    fn session(&self) -> Option<&str> {
        match self {
            OwnerMessage::Tick { context, .. } => context.session(),
            OwnerMessage::Call(unit, _) => unit.session(),
            OwnerMessage::Deliver(sent) => sent.context.session(),
            OwnerMessage::Continue(turn, _) if !turn.completion => turn.continuation.run.session(),
            OwnerMessage::Dispatch(message) => message.thread.context.session(),
            OwnerMessage::Answer { context, .. } => context.session(),
            OwnerMessage::Continue(..) | OwnerMessage::Completion(_) | OwnerMessage::EndSession { .. } | OwnerMessage::DueTick { .. } | OwnerMessage::Pass(_) | OwnerMessage::HostRun { .. } | OwnerMessage::Drop { .. } => None,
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

/// A host's answer to the keyed ask `key` made at `site`, as an owner's or a store call's mailbox holds it.
pub struct OwnerCompletion {
    pub site: CallSite,
    pub key: String,
    pub kind: CompletionKind,
    /// What the sender holds until the completion has run or is dropped unrun.
    pub receipt: Option<Receipt>,
    /// The process whose mailbox takes it, as the ask booked it (`RuntimeKernel::completion_receiver`).
    pub(crate) receiver: ProcessId,
    /// What the answered ask's step stepped in, held for it when the wait began.
    pub(crate) context: Arc<super::viewer_dispatch::RunContext>,
}

/// A value held by a mailed completion and dropped with it.
pub struct Receipt {
    _held: Box<dyn Send>,
}

impl Receipt {
    pub fn new(held: impl Send + 'static) -> Self {
        Receipt { _held: Box::new(held) }
    }
}

/// Where a delivery steps (`RuntimeKernel::unit_owner_in`).
pub(super) enum UnitOwner {
    Send(Arc<OwnerPool>, ProcessId),
    Here,
    /// A viewer's unit on state another process owns (a keyed row's, or the program's): called there, its caller parked
    /// or waiting until it replies.
    Call(Arc<OwnerPool>, ProcessId),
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
            "a dispatch nested in place on {} cannot reach trait {} row {} owned by {}: a nested dispatch holds its outer dispatch's turn and may not call another owner (EXEC-CONC-14)",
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

/// What the host holds for the dispatch a scope of its serves, opaque to the kernel: a run started on a turn that carries
/// it carries it, and a unit that run calls another owner for is answered in it.
pub type HostHandle = Arc<dyn CallerScope>;

/// What a [`HostHandle`] is to the kernel: a runner recovers its own handle's type, and no other code tests it.
pub trait CallerScope: std::any::Any + Send + Sync {
    /// The scope a unit its dispatch calls on another owner is answered in; `None` when the runner that owns it makes one.
    fn ask_scope(&self) -> Option<Box<dyn super::process_drive::AskScope>> {
        None
    }

    /// The tab the dispatch this run belongs to serves.
    fn client(&self) -> Option<Arc<str>> {
        None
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
    /// The works of the turn that sent it, and the call itself.
    from: Origin,
}

impl OwnerCall {
    fn new(slot: Arc<CalledSlot>, pool: &Arc<OwnerPool>, turn: &crate::kernel::Turn<'_>) -> Self {
        let from = turn.origin().also(Work::Call(slot.serial()));
        let callee = super::call::Callee::new(
            slot,
            "the owner ended before it stepped the unit it was called for",
            "the owner's step of the unit it was called for panicked; the message was dropped",
        );
        pool.calls_open.enroll(callee.slot());
        OwnerCall { _open: OpenCount(Arc::downgrade(pool)), callee, from }
    }

    pub(crate) fn answer(self, reply: Called) {
        let OwnerCall { _open, callee, .. } = self;
        drop(_open);
        callee.answer(Ok(reply));
    }

    fn refuse(self, error: KernelError) {
        self.answer(Err(error));
    }

    /// End the call for `down`: the unit was not stepped.
    fn end(self, down: super::call::Down) {
        let OwnerCall { _open, callee, .. } = self;
        drop(_open);
        callee.answer(Err(down));
    }
}

/// The caller's end of a call it sent: read once its slot has landed, kept in the caller's worklist while its dispatch is parked
/// (P5-4). Counted as a caller waiting until it is waited out or dropped.
pub(crate) struct PendingCall {
    slot: Arc<CalledSlot>,
    pool: std::sync::Weak<OwnerPool>,
}

impl PendingCall {
    pub(crate) fn slot(&self) -> &Arc<CalledSlot> {
        &self.slot
    }

    /// The reply of a call already landed; never waits.
    pub(crate) fn landed(self) -> Result<super::dispatch_run::CalledReply, super::dispatch_run::Fault> {
        use super::dispatch_run::Fault;
        match self.slot.take() {
            Some(Ok(called)) => called.map_err(Fault::Kernel),
            Some(Err(down)) => Err(Fault::Down(down)),
            None => Err(Fault::Kernel(KernelError::Internal("an owner call was read before it landed".into()))),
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

/// What a host does for the messages its pool's mailboxes run: it gives the scope each dispatch's asks are answered in,
/// hears what a cascade nobody waits on did, and keeps the book of the keyed asks it deferred. The kernel drives every
/// cascade itself (P-058 step 11, W3).
pub trait OwnerRunner: Send + Sync {
    /// Whether scheduler threads run the mailboxes this runner's pool holds. A runner that answers `false` has them run on the
    /// calling thread, in the canonical order (EXEC-CONC-2).
    fn threads(&self) -> bool {
        true
    }
    /// The run queue of the calling-thread scheduler this runner runs its mailboxes on; none when scheduler threads do.
    fn here_queue(&self) -> Option<&super::scheduler::here::HereQueue> {
        None
    }
    /// Whether the kernel answers its steps' asks at the ask point itself: a kernel no host drives.
    fn kernel_answers(&self) -> bool {
        false
    }
    /// The scope the asks of the dispatch `of` names are answered in, for as long as that dispatch lives.
    fn scope(&self, of: super::process_drive::AskScopeOf<'_>) -> Box<dyn super::process_drive::AskScope>;
    /// A delivery's, a tick's or a host answer's route ended with `result`: `event` and `payload` are the route's,
    /// `client_id` the tab that asked.
    fn report(&self, site: &crate::resumable::CallSite, event: &str, payload: &Value, client_id: Option<&str>, result: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>);
    /// Run a host's answer taken from a mailbox. `postponed` says the mailbox held it until [`Self::completion_waits`]
    /// answered false; a store call's completion is run with `false`.
    fn run_completion(&self, kernel: &RuntimeKernel, message: &super::Turn<'_>, completion: OwnerCompletion, postponed: bool);
    /// Whether the dispatch that asked `key` is still open: its completion is postponed in the owner's mailbox until it
    /// ends (EXEC-CONC-1).
    fn completion_waits(&self, key: &str, session_waits: &dyn Fn(&str) -> bool) -> bool;
    /// Hold the due `tick` of `trait_name` for the `.lolo` driver that runs this host's ticks; `false` with none.
    fn hold_due_tick_for_driver(&self, _trait_name: &str, _tick: &str) -> bool {
        false
    }
    /// Take the live items the kernel built, in order; the host relays each through `RuntimeKernel::live_release`.
    fn publish_live(&self, _items: Vec<crate::effects::LiveBroadcastItem>) {}
}

/// The owner's mailbox message a turn runs: which pool's, on which kernel, of what kind, and for which process; and the
/// dispatch a panic unwound through while it ran, for its containment to report.
pub(crate) struct MailboxTurn {
    pub(crate) pool: u64,
    pub(crate) to: Option<usize>,
    pub(crate) kind: MessageKind,
    pub(crate) process: ProcessId,
    /// The message's [`OwnerMessage::for_ask`]: what it parks or yields carries it on.
    for_ask: Option<super::process_drive::AskId>,
    /// The works this message is part of, read only through [`crate::kernel::Turn::origin`].
    origin: Origin,
    crashed: std::sync::atomic::AtomicU64,
}

impl MailboxTurn {
    pub(crate) fn new(pool: u64, to: Option<usize>, kind: MessageKind, process: ProcessId) -> Arc<Self> {
        Arc::new(MailboxTurn { pool, to, kind, process, for_ask: None, origin: Origin::root(), crashed: std::sync::atomic::AtomicU64::new(0) })
    }

    pub(crate) fn note_crash(&self, dispatch: u64) {
        self.crashed.store(dispatch.saturating_add(1), std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn take_crash(&self) -> Option<u64> {
        self.crashed.swap(0, std::sync::atomic::Ordering::Relaxed).checked_sub(1)
    }
}

/// Whether each completion queued in one mailbox waits, as read off its lock from wake `wakes` on.
#[derive(Default)]
struct CompletionFacts {
    wakes: Option<u64>,
    read: Vec<(ProcessId, String, bool)>,
}

impl CompletionFacts {
    fn of(&self, completion: &OwnerCompletion) -> Option<bool> {
        self.read.iter().find(|(receiver, key, _)| *receiver == completion.receiver && *key == completion.key).map(|read| read.2)
    }
}

/// The ask the message `turn` runs was admitted for ([`OwnerMessage::for_ask`]).
fn admitted_for(turn: &crate::kernel::Turn<'_>) -> Option<super::process_drive::AskId> {
    turn.mailbox().and_then(|mailbox| mailbox.for_ask)
}

/// The process a host's run for `session` belongs to: the session's, else the program's.
fn host_process(session: Option<&str>) -> ProcessId {
    session.map_or(ProcessId::Program, ProcessId::viewer)
}

/// Why a message ends without running ([`OwnerPool::end_unrun`]).
#[derive(Clone, Copy)]
enum Unrun {
    Refused,
    SessionEnded,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageKind {
    Completion,
    DueTick,
    /// A host's raw start that waited in its process's mailbox: what it starts takes its process's hold as a host's does.
    HostRun,
    /// A [`MessageKind::HostRun`] that is the kernel's own rest of a recorded message: it is not recorded.
    Resume,
    /// A [`MessageKind::HostRun`] that is a queued start ([`RuntimeKernel::host_run_or_post`]): what it posts to its own
    /// process is the rest of it, so it runs before the next start opens (EXEC-CONC-2).
    QueuedStart,
    Other,
}

impl MessageKind {
    fn is_host_run(self) -> bool {
        matches!(self, MessageKind::HostRun | MessageKind::Resume | MessageKind::QueuedStart)
    }
}

/// How a message goes into a mailbox.
#[derive(Clone, Copy)]
enum Deposit {
    /// Last, refused once the mailbox holds [`MAILBOX_BOUND`].
    Bounded,
    /// Last, never refused.
    PastBound,
    /// Ahead of ordinary mail, behind what is already there, so it runs in arrival order: a resumed turn, a
    /// continuation, the rest of a queued start. Never refused.
    Front,
    /// Ahead of everything, never refused: the rest of the running turn, its process's next turn (EXEC-CONC-9).
    Next,
}

/// The pick rank of a mailbox holding a call or a resume (0), and of any other (1): [`Runnable::rank`].
const RANK_FIRST: u8 = 0;
const RANK_LAST: u8 = 1;

/// One process's mailbox: its messages in arrival order, whether it is on a run queue or in a turn (it is on at most one,
/// so one thread runs its messages at a time), what its parked turns hold of it, and the kernel it is placed on.
struct Proc {
    queue: VecDeque<OwnerMessage>,
    /// How many messages at the head of `queue` were deposited ahead of ordinary mail.
    ahead: usize,
    /// Mail posted in a pool held for its opener: it waits for the opener's take and is never run or started.
    opener_mail: VecDeque<OwnerMessage>,
    queued: bool,
    /// When a frame's driver pass was sent, until the pass starts.
    pass_sent_ns: Option<u64>,
    /// The pick rank of the queue as it stands, read by the schedulers without taking the processes' lock.
    rank: Arc<std::sync::atomic::AtomicU8>,
    /// Its last scan met a completion, which may wait on a session's turn: a session turn's end wakes it.
    completions: bool,
    /// The turns of this process parked on a call: no message of it but a call and a parked turn's rest runs meanwhile.
    held: usize,
    /// `held` as the other processes read it without taking this process's lock.
    held_seen: Arc<std::sync::atomic::AtomicUsize>,
    /// Set under the process's lock before it leaves the table: a finder holding it looks again.
    dead: bool,
    /// The instances parked called units hold (P-058 L2): no call to one runs until its unit's rest has run.
    instances: Vec<HeldInstance>,
    /// What each parked turn, host wait or asking turn holding this process waits on, by the wait's number.
    waits: Vec<(u64, Vec<Work>)>,
    /// When its queue last went from empty to holding mail, for waking mailboxes in arrival order.
    seq: u64,
    /// The host answers now given to an ask of this process's message synchronously: a host that waits on this process from
    /// inside one would wait on the answer it is itself keeping this process from getting.
    answering: Vec<super::process_drive::AskId>,
    /// Its turns parked on host asks the I/O pool answers: nothing but their rest runs meanwhile.
    asking: usize,
    /// Host starts that found the process free and have not yet parked their dispatch on it: a start arriving meanwhile waits.
    starting: usize,
    /// Made by a `proc/submit` create: the process stays until a drop, though nothing is queued.
    created: bool,
    /// The processes a `proc/submit` monitor registered to hear of this one ending.
    monitors: Vec<ProcessId>,
    /// The holds of `held` that a `proc/submit` hold took and its release has not given back.
    holds_made: usize,
    /// How many times a wake has visited this mailbox, running or not: facts read off its lock are stale once it moves.
    wakes: u64,
}

/// A host start's hold on a free process from the instant it was found free until its dispatch holds the process itself.
pub struct StartClaim {
    pool: Arc<OwnerPool>,
    process: ProcessId,
}

impl Drop for StartClaim {
    fn drop(&mut self) {
        {
            self.pool.procs.with(&self.process, |proc| proc.starting = proc.starting.saturating_sub(1));
            self.pool.procs.retire(&self.process);
        }
        self.pool.wake_after_turn(&self.process);
    }
}

/// How a host start found its process.
pub enum HostSlot {
    /// The process was busy: the start's work is posted behind what holds it.
    Posted,
    /// The process was free: the host starts the request while the claim is held.
    Free(StartClaim),
}

/// Every process's mailbox of a pool, each behind its own lock. Lock order: the map lock (briefly, to find, insert or
/// remove), then at most one process's lock; the map lock is never held while a closure runs, and no two process locks
/// are held at once.
#[derive(Default)]
struct Procs {
    map: orbital_core_base::sync::RwLock<hashbrown::HashMap<ProcessId, Arc<Slot>>>,
    next_seq: std::sync::atomic::AtomicU64,
}

/// A process's mailbox and the lock-free view of its hold.
struct Slot {
    proc: orbital_core_base::sync::Mutex<Proc>,
    held: Arc<std::sync::atomic::AtomicUsize>,
}

impl Proc {
    fn new() -> Self {
        Proc { queue: VecDeque::new(), ahead: 0, opener_mail: VecDeque::new(), queued: false, pass_sent_ns: None, rank: Arc::new(std::sync::atomic::AtomicU8::new(RANK_LAST)), completions: false, held: 0, held_seen: Arc::new(std::sync::atomic::AtomicUsize::new(0)), dead: false, instances: Vec::new(), waits: Vec::new(), seq: 0, answering: Vec::new(), asking: 0, starting: 0, created: false, monitors: Vec::new(), holds_made: 0, wakes: 0 }
    }

    /// Put `message` in the mailbox where `how` says.
    fn put(&mut self, message: OwnerMessage, how: Deposit) {
        if Self::ranks_first(&message) {
            self.rank.store(RANK_FIRST, std::sync::atomic::Ordering::Release);
        }
        let at = match how {
            Deposit::Bounded | Deposit::PastBound => return self.queue.push_back(message),
            Deposit::Front => self.ahead,
            Deposit::Next => 0,
        };
        self.queue.insert(at, message);
        self.ahead += 1;
    }

    /// Take every dispatch that answers `reply` out of the mailbox into `taken`, which the caller drops off the lock
    /// (EXEC-CONC-15).
    fn retract(&mut self, reply: &super::viewer_dispatch::ViewerReply, taken: &mut Vec<OwnerMessage>) {
        let mut at = 0;
        while at < self.queue.len() {
            if matches!(&self.queue[at], OwnerMessage::Dispatch(sent) if sent.reply.answers(reply)) {
                taken.extend(self.take(at));
            } else {
                at += 1;
            }
        }
    }

    /// Whether work of `origin` is something this process waits on, or an answer it gives synchronously.
    fn waits_on(&self, origin: &Origin) -> bool {
        self.waits.iter().flat_map(|(_, on)| on).any(|work| origin.part_of(work)) || self.answering.iter().any(|ask| origin.part_of(&Work::Ask(*ask)))
    }

    fn waits_for_tick(&self, tick: &(String, String)) -> bool {
        self.waits.iter().flat_map(|(_, on)| on).any(|on| matches!(on, Work::Tick(trait_name, name) if *trait_name == tick.0 && *name == tick.1))
    }

    /// Whether a turn of this process is parked or asking: the one hold fact, for every kind of process.
    fn occupied(&self) -> bool {
        self.held > 0 || self.asking > 0
    }

    /// Whether a host start arriving now must wait behind what holds the process or what it already has waiting.
    fn host_start_waits(&self) -> bool {
        self.occupied() || self.starting > 0 || self.queue.iter().any(|message| matches!(message, OwnerMessage::HostRun { .. }))
    }

    /// Take the message at `at` out of the mailbox.
    fn take(&mut self, at: usize) -> Option<OwnerMessage> {
        let message = self.queue.remove(at);
        if message.is_some() && at < self.ahead {
            self.ahead -= 1;
        }
        // The rank can only fall when a first-rank message leaves.
        if message.as_ref().is_some_and(Self::ranks_first) {
            self.refresh_rank();
        }
        message
    }

    fn ranks_first(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Call(..)) || YieldedTurn::resumes(message)
    }

    fn refresh_rank(&self) {
        let first = self.queue.iter().any(Self::ranks_first);
        self.rank.store(if first { RANK_FIRST } else { RANK_LAST }, std::sync::atomic::Ordering::Release);
    }

    /// Whether the mailbox is idle and holds mail a worker may run.
    fn wakeable(&self) -> bool {
        !self.queued && !self.queue.is_empty()
    }
}

impl Slot {
    fn new() -> Arc<Slot> {
        let proc = Proc::new();
        let held = Arc::clone(&proc.held_seen);
        Arc::new(Slot { proc: orbital_core_base::sync::Mutex::new(proc), held })
    }
}

impl Proc {
    fn hold_up(&mut self) {
        self.held += 1;
        self.held_seen.store(self.held, std::sync::atomic::Ordering::Release);
    }

    fn hold_down(&mut self) {
        self.held = self.held.saturating_sub(1);
        self.held_seen.store(self.held, std::sync::atomic::Ordering::Release);
    }

    fn idle(&self) -> bool {
        self.queue.is_empty() && self.opener_mail.is_empty() && !self.queued && self.held == 0 && self.asking == 0 && self.starting == 0 && self.instances.is_empty() && !self.created && self.monitors.is_empty()
    }
}

impl Procs {
    fn slot(&self, id: &ProcessId) -> Option<Arc<Slot>> {
        self.map.read().get(id).cloned()
    }

    #[cfg(test)]
    fn has(&self, id: &ProcessId) -> bool {
        self.map.read().contains_key(id)
    }

    /// Run `f` on `id`'s process under its own lock; `None` when it has none.
    fn with<R>(&self, id: &ProcessId, f: impl FnOnce(&mut Proc) -> R) -> Option<R> {
        let slot = self.slot(id)?;
        let mut proc = slot.proc.lock();
        if proc.dead {
            return None;
        }
        Some(f(&mut proc))
    }

    /// Run `f` on `id`'s process, made first when it has none.
    fn with_or_new<R>(&self, id: &ProcessId, f: impl FnOnce(&mut Proc) -> R) -> R {
        let mut f = Some(f);
        loop {
            let found = self.slot(id);
            let slot = match found {
                Some(slot) => slot,
                None => Arc::clone(self.map.write().entry(id.clone()).or_insert_with(Slot::new)),
            };
            let mut proc = slot.proc.lock();
            if !proc.dead {
                return (f.take().expect("run once"))(&mut proc);
            }
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// Every process, found under the read lock and then locked one at a time.
    fn each(&self, mut f: impl FnMut(&ProcessId, &mut Proc)) {
        let slots: Vec<(ProcessId, Arc<Slot>)> = self.map.read().iter().map(|(id, slot)| (id.clone(), Arc::clone(slot))).collect();
        for (id, slot) in slots {
            let mut proc = slot.proc.lock();
            if !proc.dead {
                f(&id, &mut proc);
            }
        }
    }

    /// Forget `id` once it holds nothing and runs nothing.
    fn retire(&self, id: &ProcessId) {
        // The program's process lives as long as the program: its idle mailbox is kept, not re-made per dispatch.
        if matches!(id, ProcessId::Program) {
            return;
        }
        let Some(slot) = self.slot(id) else { return };
        let mut proc = slot.proc.lock();
        if !proc.dead && proc.idle() {
            proc.dead = true;
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// Take the dead `slot` out of the table, unless a new process of `id` already has its place.
    fn forget(&self, id: &ProcessId, slot: &Arc<Slot>) {
        let mut map = self.map.write();
        if map.get(id).is_some_and(|held| Arc::ptr_eq(held, slot)) {
            map.remove(id);
        }
    }
}

/// A process's mailbox as a scheduler thread runs it: one message per turn.
struct ProcRun {
    pool: std::sync::Weak<OwnerPool>,
    pool_id: u64,
    id: ProcessId,
    place: Option<usize>,
    rank: Arc<std::sync::atomic::AtomicU8>,
}

impl Runnable for ProcRun {
    fn turn(&self) -> TurnEnd {
        let Some(pool) = self.pool.upgrade() else { return TurnEnd::Empty };
        let end = pool.drain_turn(&self.id,super::scheduler::MESSAGES_PER_TURN);
        if let Some(program) = pool.program.upgrade() {
            program.ring_host();
        }
        end
    }

    fn label(&self) -> String {
        owner_label(self.place)
    }

    fn abandoned(&self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.procs.with(&self.id, |proc| proc.queued = false);
            // A pool no scheduler serves any more can start nothing: waking it would only abandon the same mailbox again.
            if pool.threads() || pool.with_here_queue(|_| ()).is_some() {
                pool.wake();
            }
        }
    }

    fn rank(&self) -> u8 {
        self.rank.load(std::sync::atomic::Ordering::Acquire)
    }

    fn process(&self) -> String {
        self.id.spelled()
    }

    fn pool(&self) -> u64 {
        self.pool_id
    }
}

/// Every process's mailbox, and the scheduler places that run viewers' sessions and program-wide rows (EXEC-CONC-10). The
/// first `sessions` schedulers place sessions, the rest rows (owner 2026-11-30); a scheduler is where a process runs, never
/// its identity, so a process's messages stay in its own mailbox in arrival order whichever kernel it is placed on.
pub(crate) struct OwnerPool {
    /// What keys each scheduler place's unit frames and scratch (P-058 W16): the place a process acts on, not a kernel.
    place_ids: Vec<u64>,
    sessions: usize,
    /// One mailbox per process with mail or a parked turn: the program's, each session's, each keyed row's and each store
    /// ask frame's (EXEC-STORE-4): a frame's deferred work is its messages, run in arrival order by one worker at a time
    /// on the row kernel the frame's key hashes to, apart from any owner a blocked asker holds and never on the program's
    /// kernel.
    procs: Procs,
    program: std::sync::Weak<RuntimeKernel>,
    /// The host's runner as [`RuntimeKernel::serve_owners`] last set it: a pool made before its host served the kernel
    /// follows the host's runner from then on.
    runner: orbital_core_base::sync::RwLock<std::sync::Weak<dyn OwnerRunner>>,
    /// The handle of the guest whose pool this is, set as it is served on its opener's scheduler; `None` for a program's.
    pub(crate) guest_name: orbital_core_base::sync::RwLock<Option<Arc<str>>>,
    /// The messages the scheduler ran for this pool.
    pub(crate) record: super::scheduler::PoolRecord,
    calls: orbital_core_base::sync::Mutex<CallCounts>,
    /// Every owner call sent and not yet answered, so a program's end can answer them all.
    calls_open: super::call::OpenCalls<Called>,
    /// Which run queue this pool's mailboxes start on, so the pools of a process spread over the scheduler's queues; the
    /// pool's identity among the pools of a process.
    id: u64,
    /// Whether scheduler threads run this pool's mailboxes; else the calling thread does ([`super::scheduler::here`]).
    threads: std::sync::atomic::AtomicBool,
    /// The due ticks the program's tick passes sent the program's mailbox (P-058 L4).
    due_ticks: DueTicks,
    /// The deliveries and ticks sent to a full mailbox and refused (`sendsRefused`).
    sends_refused: std::sync::atomic::AtomicU64,
    /// Viewers' dispatches sent to session kernels and not answered, and the viewers with one running (P5-3).
    viewer_dispatches: super::viewer_dispatch::ViewerBook,
    /// Dispatches parked on calls, which gave their scheduler thread back (P5-4): each goes to the front of its process's
    /// mailbox once its call's reply lands.
    parked: orbital_core_base::sync::Mutex<ParkedTurns>,
    /// The turns parked on host asks. Lock order: this, then `parked` or one process; never taken under a process lock.
    askers: orbital_core_base::sync::Mutex<Vec<Asker>>,
    /// What each kernel's mailbox turns have cost, by slot: the program's, then each scheduler's.
    turns: orbital_core_base::sync::Mutex<Vec<TurnStats>>,
    parks: ParkCounts,
    /// The latest parks, numbered in order, each with the call it waits on.
    park_log: orbital_core_base::sync::Mutex<(u64, VecDeque<(u64, String)>)>,
    /// Whether posted mail waits for the opener to take it instead of starting a turn (a guest the .lolo kernel runs).
    held_for_opener: std::sync::atomic::AtomicBool,
    /// Records of finished messages, kept for the next ones a turn runs.
    spare_turns: orbital_core_base::sync::Mutex<Vec<Arc<MailboxTurn>>>,
    /// What every message of the program's process is part of, made once and shared.
    program_work: Origin,
}

/// The finished message records a pool keeps: one per place a turn can run at once is enough to allocate none.
const SPARE_MAILBOX_TURNS: usize = 8;

/// The dispatches parked on calls, by park, each with the process whose mailbox its rest goes back to.
#[derive(Default)]
struct ParkedTurns {
    next: u64,
    turns: Vec<ParkedTurn>,
    /// Turns taken off `turns` and not yet back in their mailbox: still work in flight.
    waking: usize,
}

struct ParkedTurn {
    id: u64,
    /// The process whose mailbox it goes back to.
    who: ProcessId,
    turn: YieldedTurn,
    /// The hold the park itself took on `who`, given back once the rest is back at the front of its mailbox.
    hold: Option<SessionCallTurn>,
    for_ask: Option<super::process_drive::AskId>,
}

/// Why a mailbox turned a message away.
#[derive(Clone, Copy)]
enum Turned {
    Full,
    /// It is part of the work its receiver waits on (EXEC-CONC-14).
    Cycle,
}

/// A turn parked on host asks: where a tick pass one of them asks records its wait.
struct Asker {
    ask: super::process_drive::AskId,
    process: ProcessId,
    /// The works of the parked turn and of its process; the ask itself is added when read ([`OwnerPool::asker_origin`]).
    origin: Origin,
    wait: Option<(u64, (String, String))>,
}

struct AskerEntry {
    pool: Arc<OwnerPool>,
    ask: super::process_drive::AskId,
}

impl Drop for AskerEntry {
    fn drop(&mut self) {
        let gone = {
            let mut askers = self.pool.askers.lock();
            askers.iter().position(|asker| asker.ask == self.ask).map(|at| askers.swap_remove(at))
        };
        if let Some(Asker { process, wait: Some((id, _)), .. }) = gone {
            self.pool.forget_wait(id, std::iter::once(&process));
        }
    }
}

/// An instance a called unit parked on its process holds, and the store call it waits on.
struct HeldInstance {
    trait_name: String,
    row: String,
    waits_on: Option<String>,
}

/// The wait a host thread stands in ([`OwnerPool::wait_holding`]).
pub(in crate::kernel) struct WaitHolding {
    pool: Arc<OwnerPool>,
    id: u64,
    holders: Vec<ProcessId>,
}

impl Drop for WaitHolding {
    fn drop(&mut self) {
        self.pool.forget_wait(self.id, self.holders.iter());
    }
}

/// The process whose message waits on a host's synchronous answer `ask` until the guard drops.
pub(crate) struct HostAnswering {
    pool: Arc<OwnerPool>,
    process: ProcessId,
    ask: super::process_drive::AskId,
}

impl Drop for HostAnswering {
    fn drop(&mut self) {
        self.pool.procs.with(&self.process, |proc| {
            if let Some(at) = proc.answering.iter().position(|ask| *ask == self.ask) {
                proc.answering.swap_remove(at);
            }
        });
    }
}

/// A process's turn kept by its message while that message waits on a call; dropping it gives the turn back.
pub(crate) struct SessionCallTurn {
    pool: Arc<OwnerPool>,
    process: ProcessId,
    /// The instance a parked called unit holds besides its process (P-058 L2).
    instance: Option<(String, String)>,
    /// The answer a raw run it holds was started for: the host answers that run's asks as it, so what it sends the process
    /// is admitted beside the run (EXEC-CONC-3), as a parked turn's answer is. Its place on the calling-thread queue is
    /// kept until the hold drops.
    holder: Option<(super::process_drive::AskId, Option<super::scheduler::here::RawHold>)>,
}

impl SessionCallTurn {
    /// The answer a raw run this hold keeps is made under; `None` for a hold no host run took.
    pub(crate) fn ask(&self) -> Option<super::process_drive::AskId> {
        self.holder.as_ref().map(|(ask, _)| *ask)
    }

    /// What the steps of the raw run this hold keeps run under: the answer its host's own sends are admitted by.
    pub(crate) fn answering_of(&self, dispatch: u64) -> Option<super::process_drive::Answering> {
        self.ask().map(|ask| super::process_drive::Answering::of(ask, dispatch, None, false))
    }
}

impl Drop for SessionCallTurn {
    fn drop(&mut self) {
        {
            self.pool.procs.with(&self.process, |proc| {
                if let Some((trait_name, row)) = self.instance.take() {
                    if let Some(at) = proc.instances.iter().position(|held| held.trait_name == trait_name && held.row == row) {
                        proc.instances.swap_remove(at);
                    }
                }
                if let Some(at) = self.holder.as_ref().and_then(|(ask, _)| proc.answering.iter().position(|held| held == ask)) {
                    proc.answering.swap_remove(at);
                }
                proc.hold_down();
            });
            self.pool.procs.retire(&self.process);
        };
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        self.pool.wake_after_turn(&self.process);
        if let Some((_, Some(held))) = self.holder.take() {
            if let Some(runner) = self.pool.runner() {
                if let Some(queue) = runner.here_queue() {
                    queue.released(held);
                }
            }
        }
    }
}

static NEXT_POOL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What one kernel's mailbox turns have cost: messages run, and nanoseconds they ran (zero where the host has no monotonic
/// clock).
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct TurnStats {
    pub(crate) entries: u64,
    pub(crate) held_ns: u64,
}

/// How many schedulers run sessions, and as many again rows: one per core the program kernel does not already hold, at
/// least one.
fn scheduler_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 9) - 1
}

impl OwnerPool {
    /// The program's one pool, made with its kernel (P-058 W19b): every process's mailbox and the scheduler places. A host
    /// serves it ([`RuntimeKernel::serve_owners`]); until then nothing runs its mailboxes.
    pub(crate) fn new(program: std::sync::Weak<RuntimeKernel>) -> Arc<Self> {
        let sessions = scheduler_count();
        let count = 2 * sessions;
        let place_ids = (0..count).map(|_| super::NEXT_KERNEL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).collect();
        let runner: std::sync::Weak<dyn OwnerRunner> = std::sync::Weak::<super::here_runner::HereRunner>::new();
        let id = NEXT_POOL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Arc::new(OwnerPool { place_ids, sessions, procs: Default::default(), threads: std::sync::atomic::AtomicBool::new(false), program, runner: orbital_core_base::sync::RwLock::new(runner), guest_name: Default::default(), record: Default::default(), calls: Default::default(), calls_open: Default::default(), id, due_ticks: Default::default(), sends_refused: Default::default(), viewer_dispatches: Default::default(), parked: Default::default(), askers: Default::default(), turns: Default::default(), parks: Default::default(), park_log: Default::default(), held_for_opener: Default::default(), spare_turns: Default::default(), program_work: Origin::root().also(Work::Program) })
    }

    /// What a message of `process` is part of by being its own.
    fn process_origin(&self, process: &ProcessId) -> Origin {
        match process {
            ProcessId::Program => self.program_work.clone(),
            ProcessId::StoreCall(frame) => Origin::root().also(Work::Frame(Arc::clone(frame))),
            ProcessId::Session(_) | ProcessId::Row(..) => Origin::root(),
        }
    }

    /// This pool's identity among the pools of the process.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The mailbox message `process` runs, of no particular kind.
    #[cfg(test)]
    pub(crate) fn plain_message(&self, process: ProcessId) -> Arc<MailboxTurn> {
        self.mailbox_turn_for(self.place_of(&process), MessageKind::Other, process, None)
    }

    /// The program kernel this pool serves.
    pub(crate) fn program(&self) -> std::sync::Weak<RuntimeKernel> {
        self.program.clone()
    }

    /// The scheduler kernel `id`'s mailbox runs on: the process alone says (P-058 W16 slice 1); the program's is its own.
    fn place_of(&self, id: &ProcessId) -> Option<usize> {
        use std::hash::{Hash, Hasher};
        match id {
            ProcessId::Program => None,
            ProcessId::Session(session) => Some(self.session_scheduler(session)),
            ProcessId::StoreCall(frame) => Some(self.store_call_scheduler(frame)),
            ProcessId::Row(owner, row) => {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                owner.hash(&mut hasher);
                row.hash(&mut hasher);
                Some(self.sessions + (hasher.finish() % (self.place_ids.len() - self.sessions) as u64) as usize)
            }
        }
    }

    fn session_scheduler(&self, session: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "session".hash(&mut hasher);
        session.hash(&mut hasher);
        (hasher.finish() % self.sessions as u64) as usize
    }

    /// What names the mailbox of `trait_name`'s keyed row: the one process id its record key shares (`row_owner`).
    fn row_owner(&self, trait_name: &str) -> std::sync::Arc<str> {
        self.program.upgrade().map_or_else(|| trait_name.into(), |program| program.row_owner(trait_name))
    }

    fn row_id(&self, trait_name: &str, row: &str) -> ProcessId {
        ProcessId::Row(self.row_owner(trait_name), row.into())
    }

    fn scheduler_of(&self, trait_name: &str, row: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.row_owner(trait_name).hash(&mut hasher);
        row.hash(&mut hasher);
        self.sessions + (hasher.finish() % (self.place_ids.len() - self.sessions) as u64) as usize
    }

    /// The row kernel a store call's messages step on: its key hashed onto the row kernels, so independent asks
    /// run in parallel and none waits on the program's kernel.
    fn store_call_scheduler(&self, frame: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "frame".hash(&mut hasher);
        frame.hash(&mut hasher);
        self.sessions + (hasher.finish() % (self.place_ids.len() - self.sessions) as u64) as usize
    }

    /// The process `message`, sent to the kernel `to`, is mail for.
    fn process_of(&self, to: Option<usize>, message: &OwnerMessage) -> ProcessId {
        let row = |trait_name: &str, row: &str| self.row_id(trait_name, row);
        if let OwnerMessage::Pass(pass) = message {
            return ProcessId::store_call(pass.call.key());
        }
        let Some(index) = to else { return ProcessId::Program };
        let on_session = index < self.sessions;
        match message {
            OwnerMessage::Pass(_) => ProcessId::Program,
            OwnerMessage::EndSession { session, .. } => ProcessId::viewer(session),
            OwnerMessage::Tick { trait_name, rows, context, .. } => match context.session() {
                Some(session) => ProcessId::viewer(session),
                None => row(trait_name, rows.first().map_or("", |(_, row)| row.as_str())),
            },
            OwnerMessage::Deliver(sent) => match (sent.context.session_held(), on_session) {
                (Some(session), true) => ProcessId::viewer(session),
                _ => match &sent.at {
                    Some(at) => row(&at.0, &at.1),
                    None => row(sent.trait_name(), sent.row()),
                },
            },
            OwnerMessage::Completion(completion) => completion.receiver.clone(),
            OwnerMessage::Call(unit, _) => row(unit.trait_name(), unit.row()),
            OwnerMessage::Dispatch(dispatch) if on_session => ProcessId::viewer(&dispatch.viewer),
            OwnerMessage::Dispatch(dispatch) => match &dispatch.dispatch.target {
                Some((trait_name, at)) => row(trait_name, at),
                None => row("", &dispatch.viewer),
            },
            OwnerMessage::Drop { id, .. } => id.clone(),
            OwnerMessage::DueTick { .. } | OwnerMessage::Continue(..) | OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } => ProcessId::Program,
        }
    }

    /// The one kernel every process of the program steps on (P-058 W16).
    fn kernel(&self) -> Option<Arc<RuntimeKernel>> {
        self.program.upgrade()
    }

    /// Whether `turn` is running a step at place `to`.
    fn inside_unit_of(&self, turn: &crate::kernel::Turn<'_>, to: Option<usize>) -> bool {
        turn.inside_unit() && turn.owner_index() == to
    }

    /// Whether `turn` is running a step at a scheduler place.
    fn inside_unit_of_a_scheduler(&self, turn: &crate::kernel::Turn<'_>) -> bool {
        turn.inside_unit() && turn.owner_index().is_some()
    }

    /// A reply for work a host waits on that the kernel answers itself, ended with the viewers' dispatches when the program ends.
    /// On the calling-thread scheduler a send only enqueues, so its reply's waiter runs what is runnable until it lands.
    pub(crate) fn viewer_dispatches_reply_to(self: &Arc<Self>) -> (super::viewer_dispatch::ViewerReplyTo, super::viewer_dispatch::ViewerReply) {
        let (reply, mut waiting) = self.viewer_dispatches.reply_to(&self.program);
        if !self.threads() {
            waiting.here = Some(Arc::downgrade(self));
        }
        (reply, waiting)
    }

    /// Send `dispatch` to the mailbox `to` names, run as `to`'s context says: no thread is read, so any thread may send it.
    pub(crate) fn resend(self: &Arc<Self>, to: &super::viewer_dispatch::Resend, dispatch: super::viewer_dispatch::ViewerDispatch) -> super::viewer_dispatch::ViewerReply {
        self.send_dispatch(to, dispatch, Deposit::Bounded)
    }

    fn send_dispatch(self: &Arc<Self>, to: &super::viewer_dispatch::Resend, dispatch: super::viewer_dispatch::ViewerDispatch, how: Deposit) -> super::viewer_dispatch::ViewerReply {
        let mut dispatch = dispatch;
        if let Some(asker) = dispatch.for_ask.and_then(|ask| self.asker_origin(ask)) {
            dispatch.origin.join(&asker);
        }
        let (reply, mut waiting) = self.viewer_dispatches_reply_to();
        waiting.resend = Some(to.clone());
        waiting.for_ask = dispatch.for_ask;
        waiting.origin = dispatch.origin.clone();
        let message = Box::new(super::viewer_dispatch::ViewerMessage { dispatch, thread: to.thread.clone(), viewer: to.viewer.clone(), reply });
        let id = to.to.clone();
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?id, "owner message");
        match self.deposit(&id, OwnerMessage::Dispatch(message), how) {
            Ok(true) => self.start(id),
            Ok(false) => {}
            Err((message, why)) => self.turn_away(&id, message, why),
        }
        waiting
    }

    /// Answer a message `id`'s mailbox turned away. Called off every lock.
    fn turn_away(self: &Arc<Self>, id: &ProcessId, message: OwnerMessage, why: Turned) {
        match why {
            Turned::Full => self.end_unrun(None, id, message, Unrun::Refused),
            Turned::Cycle => self.refuse_all(vec![(id.clone(), message)]),
        }
    }

    /// A dispatch that could never be answered is refused to its poster (EXEC-CONC-14). Called off every lock.
    fn refuse_wait_cycle(id: &ProcessId, message: Box<super::viewer_dispatch::ViewerMessage>) {
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %id.spelled(), origin = ?message.dispatch.origin, "owner:store-wait-cycle-refused");
        message.reply.send(Err(crate::kernel::Turn::refused_post().into()));
    }

    /// What `run` is parked on: its store calls with no reply yet and the owner calls it waits for.
    fn waited(run: &crate::resumable::DispatchContinuation) -> Vec<Work> {
        let mut on: Vec<Work> = run.open_store_calls().into_iter().filter(|(call, _)| !call.ready()).map(|(call, _)| Work::Frame(Arc::from(call.key()))).collect();
        let children = RuntimeKernel::child_waits(run);
        let calls: Vec<&Arc<CalledSlot>> = if children.is_empty() {
            run.parked_on_owner_call().into_iter().collect()
        } else {
            children
                .iter()
                .filter_map(|wait| match wait {
                    ChildWait::Owner(slot) => Some(slot),
                    ChildWait::Store(_) => None,
                })
                .collect()
        };
        on.extend(calls.into_iter().filter(|slot| !slot.ready()).map(|slot| Work::Call(slot.serial())));
        on
    }

    /// Record that wait `id` holds `holders` until the work `on` answers, and extend to every tick pass that waits on
    /// the parked turn of `parked` or on a holder; the refused messages are answered off every lock ([`Self::refuse_all`]).
    fn record_wait(&self, id: u64, holders: &[ProcessId], on: Vec<Work>, parked: &Origin) -> Vec<(ProcessId, OwnerMessage)> {
        let mut refused = Vec::new();
        if on.is_empty() {
            return refused;
        }
        for process in holders {
            refused.extend(self.wait_on(process, id, on.clone()));
        }
        let askers = self.askers.lock();
        for asker in askers.iter() {
            let Some((wait, tick)) = &asker.wait else { continue };
            let behind = parked.part_of(&Work::Tick(tick.0.clone(), tick.1.clone()))
                || parked.part_of(&Work::Program)
                || holders.iter().any(|holder| matches!(holder, ProcessId::Program))
                || self.works_waited_by(&asker.process).iter().any(|work| parked.part_of(work) || holders.iter().any(|holder| matches!((holder, work), (ProcessId::StoreCall(own), Work::Frame(frame)) if own == frame)));
            if behind {
                refused.extend(self.wait_on(&asker.process, *wait, on.clone()));
            }
        }
        refused
    }

    /// The works of the turn parked on `ask`, the ask itself included: what is sent for that ask is part of them too.
    fn asker_origin(&self, ask: super::process_drive::AskId) -> Option<Origin> {
        self.askers.lock().iter().find(|asker| asker.ask == ask).map(|asker| asker.origin.also(Work::Ask(ask)))
    }

    fn forget_wait<'a>(&self, id: u64, holders: impl Iterator<Item = &'a ProcessId>) {
        for process in holders {
            self.procs.with(process, |proc| proc.waits.retain(|(wait, _)| *wait != id));
        }
    }

    fn refuse_all(self: &Arc<Self>, refused: Vec<(ProcessId, OwnerMessage)>) {
        for (process, message) in refused {
            match message {
                OwnerMessage::Dispatch(message) => Self::refuse_wait_cycle(&process, message),
                OwnerMessage::Call(_, call) => call.refuse(KernelError::SelfWait(format!("a call reached {}, which waits for work the call is part of (EXEC-CONC-14)", process.spelled()))),
                OwnerMessage::DueTick { trait_name, tick, waiter: Some(waiter), .. } => {
                    waiter.reply.send(Err(KernelError::SelfWait(WAIT_CYCLE.to_string()).into()));
                    let step = self.due_ticks.book.lock().chain_ended(&(trait_name, tick));
                    self.firing_moved(step);
                }
                OwnerMessage::Tick { trait_name, tick, due: true, .. } => {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), trait_name = %trait_name, tick = %tick, why = WAIT_CYCLE, "owner:tick-part-refused");
                    self.sends_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let step = self.due_ticks.book.lock().chain_ended(&(trait_name, tick));
                    self.firing_moved(step);
                }
                OwnerMessage::Pass(pass) => self.refuse_call_of(pass.call.key(), WAIT_CYCLE.to_string()),
                OwnerMessage::Completion(completion) => self.refuse_call_of(&completion.key, WAIT_CYCLE.to_string()),
                OwnerMessage::Answer { answer, .. } => {
                    tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), why = WAIT_CYCLE, "owner:answer-refused");
                    drop(answer);
                }
                OwnerMessage::HostRun { work, .. } => {
                    tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), why = WAIT_CYCLE, "owner:host-work-refused");
                    drop(work);
                }
                message @ (OwnerMessage::DueTick { waiter: None, .. } | OwnerMessage::Tick { due: false, .. } | OwnerMessage::Deliver(_) | OwnerMessage::Continue(..) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. }) => {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), message = %message.point_in(&process), "owner: a message no wait cycle refuses was refused and dropped");
                }
            }
        }
    }

    /// A host thread's wait in place for `run`, part of `parked`'s works: the processes its host hold and `session` keep
    /// wait on what it is parked on until the guard drops, as a parked turn's do.
    pub(in crate::kernel) fn wait_holding(self: &Arc<Self>, run: &crate::resumable::DispatchContinuation, session: Option<&SessionCallTurn>, parked: &Origin) -> WaitHolding {
        let holders: Vec<ProcessId> = run.host_hold.as_deref().into_iter().chain(session).map(|held| held.process.clone()).collect();
        let id = {
            let mut parked = self.parked.lock();
            parked.next += 1;
            parked.next - 1
        };
        self.refuse_all(self.record_wait(id, &holders, Self::waited(run), parked));
        WaitHolding { pool: Arc::clone(self), id, holders }
    }

    /// Record that `process` waits `on` under wait `id`, and take out of its mailbox what would wait on it in turn.
    fn wait_on(&self, process: &ProcessId, id: u64, on: Vec<Work>) -> Vec<(ProcessId, OwnerMessage)> {
        self.procs.with_or_new(process, |proc| {
            proc.waits.push((id, on));
            let mut refused = Vec::new();
            let mut at = 0;
            while at < proc.queue.len() {
                if self.closes_cycle(proc, &proc.queue[at]) {
                    refused.extend(proc.take(at).map(|message| (process.clone(), message)));
                } else {
                    at += 1;
                }
            }
            refused
        })
    }

    fn works_waited_by(&self, process: &ProcessId) -> Vec<Work> {
        self.procs.with(process, |proc| proc.waits.iter().flat_map(|(_, on)| on.iter().cloned()).collect()).unwrap_or_default()
    }

    /// Whether `proc` holds back a queued part of `tick`'s firing.
    fn holds_part_of(&self, proc: &Proc, tick: &(String, String)) -> bool {
        proc.queue.iter().any(|message| matches!(message, OwnerMessage::Tick { trait_name, tick: name, due: true, .. } if *trait_name == tick.0 && *name == tick.1) && !self.admits_under_hold(proc, message))
    }

    /// Everything `tick`'s firing rests on: what the program's process, the parked chains of the firing and the processes
    /// holding a queued part of it wait on, and what that work waits on in turn.
    fn behind(&self, tick: &(String, String)) -> Vec<Work> {
        let tick_work = Work::Tick(tick.0.clone(), tick.1.clone());
        let mut works = self.works_waited_by(&ProcessId::Program);
        for parked in self.parked.lock().turns.iter().filter(|parked| parked.turn.origin.part_of(&tick_work)) {
            works.extend(Self::waited(&parked.turn.continuation));
        }
        self.procs.each(|_, proc| {
            if self.holds_part_of(proc, tick) {
                works.extend(proc.waits.iter().flat_map(|(_, on)| on.iter().cloned()));
            }
        });
        self.resting_on(works)
    }

    /// The refusal of a follower of `origin`'s works joining the open store call `frame` when that call's frame waits,
    /// directly or through what it waits on, for one of them (EXEC-CONC-14). Holds one process lock at a time.
    pub(crate) fn join_refusal(&self, frame: &str, origin: &Origin) -> Option<super::call::Down> {
        let slot = self.procs.map.read().get(&super::process::ProcessRef::StoreCall(frame)).cloned()?;
        let (direct, works) = {
            let proc = slot.proc.lock();
            if proc.dead {
                return None;
            }
            (proc.waits_on(origin), proc.waits.iter().flat_map(|(_, on)| on.iter().cloned()).collect::<Vec<_>>())
        };
        (direct || self.resting_on(works).iter().any(|work| origin.part_of(work))).then(|| super::call::Down::Refused(WAIT_CYCLE.to_string()))
    }

    /// `works`, and what that work waits on in turn.
    fn resting_on(&self, mut works: Vec<Work>) -> Vec<Work> {
        let mut at = 0;
        while at < works.len() {
            let work = works[at].clone();
            let more = match &work {
                Work::Frame(frame) => self.works_waited_by(&ProcessId::StoreCall(Arc::clone(frame))),
                Work::Call(_) => self.parked.lock().turns.iter().filter(|parked| parked.turn.origin.part_of(&work)).flat_map(|parked| Self::waited(&parked.turn.continuation)).collect(),
                Work::Program | Work::Tick(..) | Work::Ask(_) => Vec::new(),
            };
            for next in more {
                if !works.contains(&next) {
                    works.push(next);
                }
            }
            at += 1;
        }
        works
    }

    fn note_asking(self: &Arc<Self>, message: &crate::kernel::Turn<'_>, process: ProcessId, ask: super::process_drive::AskId) -> AskerEntry {
        let mut origin = message.origin();
        origin.join(&self.process_origin(&process));
        let asker = Asker { ask, process, origin, wait: None };
        self.askers.lock().push(asker);
        AskerEntry { pool: Arc::clone(self), ask }
    }

    /// The tick pass asking `ask` waits for `tick`'s next run: record what that wait rests on. `false`, recording nothing
    /// new, when the asking turn is itself part of it.
    fn await_tick(self: &Arc<Self>, ask: super::process_drive::AskId, tick: &(String, String)) -> bool {
        let (process, refused) = {
            let mut askers = self.askers.lock();
            let Some(asker) = askers.iter_mut().find(|asker| asker.ask == ask) else { return true };
            if let Some((id, _)) = asker.wait.take() {
                self.forget_wait(id, std::iter::once(&asker.process));
            }
            let behind = self.behind(tick);
            let tick_work = Work::Tick(tick.0.clone(), tick.1.clone());
            if asker.origin.part_of(&tick_work) || behind.iter().any(|work| asker.origin.part_of(work)) {
                return false;
            }
            let id = {
                let mut parked = self.parked.lock();
                parked.next += 1;
                parked.next - 1
            };
            asker.wait = Some((id, tick.clone()));
            let process = asker.process.clone();
            let mut on = vec![tick_work];
            if process != ProcessId::Program {
                on.push(Work::Program);
            }
            on.extend(behind);
            let refused = self.wait_on(&process, id, on);
            (process, refused)
        };
        self.refuse_all(refused);
        self.wake_process(&process);
        true
    }

    /// Whether a firing ended with none queued behind it; a queued one goes to the program's mailbox.
    fn firing_moved(self: &Arc<Self>, step: FiringStep) -> bool {
        match step {
            FiringStep::Open => false,
            FiringStep::Done => true,
            FiringStep::Next(message) => {
                let to = self.process_of(None, &message);
                // A refusal has already been answered ([`Self::turn_away`]).
                let _ = self.mail_as(to, message, Deposit::PastBound);
                false
            }
        }
    }

    /// Mail a tick's firing on rows `id` owns; one a due tick's firing sends is a chain of that firing until it ends.
    fn mail_tick(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) {
        let part = match &message {
            OwnerMessage::Tick { trait_name, tick, due: true, .. } => Some((trait_name.clone(), tick.clone())),
            _ => None,
        };
        if let Some(tick) = &part {
            self.due_ticks.part_sent(tick);
        }
        // A part refused as a wait cycle has already had its chain ended ([`Self::refuse_all`]).
        if let Err(Turned::Full) = self.mail_as(id, message, Deposit::Bounded) {
            if let Some(tick) = part {
                let step = self.due_ticks.book.lock().chain_ended(&tick);
                self.firing_moved(step);
            }
        }
    }

    /// Take a viewer's dispatch whose waiter was refused back out of every mailbox: its poster has its refusal, so it never
    /// runs (EXEC-CONC-2).
    pub(crate) fn withdraw(&self, reply: &super::viewer_dispatch::ViewerReply) {
        let mut taken = Vec::new();
        self.procs.each(|_, proc| proc.retract(reply, &mut taken));
        drop(taken);
    }

    /// Put `message` in the mailbox of process `id`; `false` when the mailbox turned it away ([`Self::turn_away`]).
    pub(crate) fn mail(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) -> bool {
        self.mail_as(id, message, Deposit::Bounded).is_ok()
    }

    fn mail_as(self: &Arc<Self>, id: ProcessId, message: OwnerMessage, how: Deposit) -> Result<(), Turned> {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?id, "owner message");
        match self.deposit(&id, message, how) {
            Ok(start) => {
                if start {
                    self.start(id);
                }
                Ok(())
            }
            Err((message, why)) => {
                self.turn_away(&id, message, why);
                Err(why)
            }
        }
    }


    /// [`Self::mail`] for a `proc/submit` post: in a pool that holds posted mail for its opener it waits to be taken.
    pub(crate) fn post(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) -> bool {
        if !self.held_for_opener.load(std::sync::atomic::Ordering::Acquire) {
            return self.mail(id, message);
        }
        let held = self.procs.with_or_new(&id, |proc| {
            if proc.opener_mail.len() >= MAILBOX_BOUND {
                return Err(message);
            }
            if proc.queue.is_empty() && proc.opener_mail.is_empty() {
                proc.seq = self.procs.next_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            proc.opener_mail.push_back(message);
            Ok(())
        });
        match held {
            Ok(()) => true,
            Err(message) => {
                self.end_unrun(None, &id, message, Unrun::Refused);
                false
            }
        }
    }

    /// Put `message` in `id`'s mailbox as `how` says; answers whether the mailbox needs starting on a run queue, or the
    /// message back when it closes a wait cycle or the full mailbox refuses it. Judged and put under one lock: a park that
    /// starts waiting sees the message or refuses it here.
    fn deposit(&self, id: &ProcessId, message: OwnerMessage, how: Deposit) -> Result<bool, (OwnerMessage, Turned)> {
        self.procs.with_or_new(id, |proc| {
            if self.closes_cycle(proc, &message) {
                return Err((message, Turned::Cycle));
            }
            if matches!(how, Deposit::Bounded) && proc.queue.len() >= MAILBOX_BOUND {
                return Err((message, Turned::Full));
            }
            Ok(self.put_in(proc, message, how))
        })
    }

    /// [`Self::deposit`] under `proc`'s lock, past the bound's check; answers whether the mailbox needs starting.
    fn put_in(&self, proc: &mut Proc, message: OwnerMessage, how: Deposit) -> bool {
        if proc.queue.is_empty() {
            proc.seq = self.procs.next_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if matches!(message, OwnerMessage::Pass(_)) {
            proc.pass_sent_ns = Some(super::scheduler::clock_ns());
        }
        proc.put(message, how);
        !std::mem::replace(&mut proc.queued, true)
    }

    /// Take the first event delivery out of `id`'s mailbox: its event and payload. An event named in `except` is skipped and stays. Calls, resumes and the rest stay.
    pub(crate) fn take_event(&self, id: &ProcessId, except: &[String]) -> Option<(String, Value)> {
        let opener = self.held_for_opener.load(std::sync::atomic::Ordering::Acquire);
        let delivery = |message: &OwnerMessage| matches!(message, OwnerMessage::Deliver(sent) if !except.contains(&sent.item.event));
        let taken = self.procs.with(id, |proc| {
            if opener {
                let at = proc.opener_mail.iter().position(delivery)?;
                proc.opener_mail.remove(at)
            } else {
                let at = proc.queue.iter().position(delivery)?;
                proc.take(at)
            }
        })??;
        match taken {
            OwnerMessage::Deliver(sent) => Some((sent.item.event, (*sent.item.payload).clone())),
            _ => None,
        }
    }

    /// [`Self::mail`] past the bound: an end, or a delivery its instance had already taken and postponed, is never refused.
    pub(in crate::kernel) fn send_past_bound(self: &Arc<Self>, to: Option<usize>, message: OwnerMessage) {
        let id = self.process_of(to, &message);
        if let Ok(true) = self.deposit(&id, message, Deposit::PastBound) {
            self.start(id);
        }
    }

    /// Put `turn` ahead of `who`'s ordinary mail, past its bound, as `how` says: it is not new mail.
    fn send_front(self: &Arc<Self>, who: ProcessId, turn: Box<YieldedTurn>, for_ask: Option<super::process_drive::AskId>, how: Deposit) {
        let resumes = turn.resume.is_some();
        let start = self.deposit(&who, OwnerMessage::Continue(turn, for_ask), how).unwrap_or(false);
        match (start, resumes) {
            (true, true) => self.start_next(who),
            (true, false) => self.start(who),
            _ => {}
        }
    }

    /// Park `turn`, whose dispatch waits on `call`, for `who`'s mailbox: once the call's reply lands, whatever lands it puts
    /// the turn at the front of that mailbox.
    fn park(self: &Arc<Self>, who: ProcessId, turn: YieldedTurn, for_ask: Option<super::process_drive::AskId>, call: &super::store_park::StoreCall) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %who.spelled(), call = %call.key(), "owner:parked-on-call");
        self.park_until(who, turn, for_ask, None, |wake| call.when_ready(wake));
    }

    /// Park `turn`, whose dispatch waits on the reply to a call it sent another owner (P5-4), as [`Self::park`] does.
    fn park_on_owner_call(self: &Arc<Self>, who: ProcessId, turn: YieldedTurn, for_ask: Option<super::process_drive::AskId>, slot: &CalledSlot) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %who.spelled(), what = %turn.what, "owner:parked-on-owner-call");
        self.park_until(who, turn, for_ask, None, |wake| slot.when_ready(wake));
    }

    /// Park `turn`, a message of store ask `frame` run on kernel `to` that waits on a call (P-058 L5): the frame's mailbox
    /// runs nothing else until its rest, which goes to the front of the frame's mailbox once the call has its reply.
    fn park_store_call(self: &Arc<Self>, frame: &str, turn: YieldedTurn, when_ready: impl FnOnce(super::store_park::Wake)) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame, what = %turn.what, "owner:frame-parked");
        let who = ProcessId::store_call(frame);
        let hold = self.hold(who.clone());
        self.park_until(who, turn, None, Some(hold), when_ready);
    }

    /// Hold `process` while a turn of its is parked: the same for a program, a session, a row and a store call. A called
    /// unit, and a completion's route on its row, hold their instance besides ([`RuntimeKernel::hold_parked_turn`]).
    fn hold(self: &Arc<Self>, process: ProcessId) -> SessionCallTurn {
        self.procs.with_or_new(&process, Proc::hold_up);
        SessionCallTurn { pool: Arc::clone(self), process, instance: None, holder: None }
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

    fn park_until(self: &Arc<Self>, who: ProcessId, mut turn: YieldedTurn, for_ask: Option<super::process_drive::AskId>, hold: Option<SessionCallTurn>, when_ready: impl FnOnce(super::store_park::Wake)) {
        turn.parked_ns = super::scheduler::clock_ns();
        let on = Self::waited(&turn.continuation);
        let origin = turn.origin.clone();
        let holders: Vec<ProcessId> = turn.session_turn.iter().chain(hold.iter()).map(|held| held.process.clone()).collect();
        let id = {
            let mut parked = self.parked.lock();
            let id = parked.next;
            parked.next += 1;
            parked.turns.push(ParkedTurn { id, who, turn, hold, for_ask });
            id
        };
        let refused = self.record_wait(id, &holders, on, &origin);
        let pool = Arc::downgrade(self);
        when_ready(Box::new(move || {
            if let Some(pool) = pool.upgrade() {
                pool.unpark(id);
            }
        }));
        self.refuse_all(refused);
    }

    fn unpark(self: &Arc<Self>, id: u64) {
        let woken = {
            let mut parked = self.parked.lock();
            let woken = parked.turns.iter().position(|held| held.id == id).map(|at| parked.turns.swap_remove(at));
            parked.waking += usize::from(woken.is_some());
            woken
        };
        if let Some(ParkedTurn { who, mut turn, hold, for_ask, .. }) = woken {
            self.forget_wait(id, turn.session_turn.iter().chain(hold.iter()).map(|held| &held.process));
            if !turn.abandoned {
                let landed_ns = super::scheduler::clock_ns();
                if turn.viewer {
                    self.viewer_dispatches.times.parked.since(turn.parked_ns);
                }
                turn.resume = Some(Resume { landed_ns });
            }
            self.send_front(who, Box::new(turn), for_ask, Deposit::Front);
            self.parked.lock().waking -= 1;
            self.ring_host();
            drop(hold);
        }
    }

    /// `session` ended while dispatches of its were parked on calls: each is dropped now, its waiter answered with the
    /// error and the session's turn given back; what is left waits for its call only to end the call's frame.
    fn abandon_parked_of(&self, session: &str) {
        let dropped: Vec<(Option<super::process_drive::Held>, Option<SessionCallTurn>)> = {
            let mut parked = self.parked.lock();
            // One rule for every process (G-ORBITAL-CORE-339): a store call's run is the program's work and names no session.
            parked
                .turns
                .iter_mut()
                .filter(|held| !held.turn.abandoned && !held.turn.completion && held.turn.continuation.run.session() == Some(session))
                .map(|held| {
                    held.turn.abandoned = true;
                    (held.turn.held.take(), held.turn.session_turn.take())
                })
                .collect()
        };
        if !dropped.is_empty() {
            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, session, parked = dropped.len(), "owner: a parked dispatch's session ended; the dispatch is dropped");
        }
        drop(dropped);
    }

    /// The one place a message that will not run ends (EXEC-CONC-11), whatever its kind: whoever waits on it hears why and
    /// what it held is let go. `Refused`: `to`'s full mailbox refused it; a call is answered with the refusal, a viewer's
    /// dispatch with a refused call, a sent delivery or tick counted (`sendsRefused`, its sender hears it from
    /// [`Self::mail`]'s answer), and any message of a store call, or a completion, fails its ask's call as a pass that
    /// failed does. `SessionEnded`: the session it steps ended before it began; the rest of a dispatch that was parked is
    /// abandoned (it only ends the frames of its open store calls), and every other kind is dropped, its waiter answered
    /// `Down::Ended` by what it carries.
    fn end_unrun(&self, kernel: Option<&RuntimeKernel>, id: &ProcessId, message: OwnerMessage, why: Unrun) {
        match why {
            Unrun::Refused => tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %id.spelled(), message = %message.point_in(id), bound = MAILBOX_BOUND, "an owner's mailbox is full: the message is refused"),
            Unrun::SessionEnded => tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, message = %message.point_in(id), "owner message: a message of an ended session dropped unrun"),
        }
        match (why, id, message) {
            (Unrun::Refused, _, OwnerMessage::Pass(pass)) => self.refuse_call_of(pass.call.key(), refused_text()),
            (Unrun::Refused, _, OwnerMessage::Call(_, call)) => call.end(super::call::Down::Refused(refused_text())),
            (Unrun::Refused, _, OwnerMessage::Dispatch(message)) => message.reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Refused(refused_text())))),
            (Unrun::Refused, _, OwnerMessage::Deliver(_) | OwnerMessage::Tick { .. }) => {
                self.sends_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            (Unrun::Refused, _, OwnerMessage::Completion(completion)) => self.refuse_call_of(&completion.key, refused_text()),
            (Unrun::SessionEnded, _, OwnerMessage::Dispatch(message)) => {
                let session = message.viewer.clone();
                message.reply.send(Err(crate::resumable::DispatchError::Kernel(super::KernelError::SessionEnded { session })))
            }
            (Unrun::SessionEnded, _, OwnerMessage::Continue(turn, _)) => match kernel {
                Some(kernel) => kernel.program_turn().end_abandoned(*turn),
                None => drop(turn),
            },
            (_, _, message) => drop(message),
        }
    }

    /// Start a drain of every idle mailbox `wanted` names that holds messages, in the order their mail arrived; answers
    /// how many.
    fn wake_where(self: &Arc<Self>, wanted: impl Fn(&ProcessId, &Proc) -> bool) -> u64 {
        let mut woken: Vec<(u64, ProcessId)> = {
            let mut woken = Vec::new();
            self.procs.each(|id, proc| {
                proc.wakes += 1;
                if proc.wakeable() && wanted(id, proc) {
                    proc.queued = true;
                    woken.push((proc.seq, id.clone()));
                }
            });
            woken
        };
        woken.sort_by_key(|(seq, ..)| *seq);
        let count = woken.len() as u64;
        for (_, id) in woken {
            self.start(id);
        }
        count
    }

    /// Start a drain of every idle mailbox that holds messages: a dispatch whose completions were postponed has ended.
    pub(crate) fn wake(self: &Arc<Self>) {
        self.wake_where(|_, _| true);
    }

    /// Work a host's idle test counts ([`Self::busy`]) has ended: its bell rings, whether or not a turn is left to ring it.
    fn ring_host(&self) {
        if let Some(program) = self.program.upgrade() {
            program.ring_host();
        }
    }

    /// Start a drain of `id`'s mailbox when it is idle and holds messages.
    pub(crate) fn wake_process(self: &Arc<Self>, id: &ProcessId) -> bool {
        let start = self.procs.with(id, |proc| {
            proc.wakes += 1;
            proc.wakeable().then(|| proc.queued = true)
        }).flatten();
        if start.is_some() {
            self.start(id.clone());
        }
        start.is_some()
    }

    /// A process's turn came back: wake its own mailbox, whose messages waited on it, and each mailbox whose last scan met
    /// a completion, which may wait on it (a keyed ask completes where its row lives). No other message waits on a turn.
    fn wake_after_turn(self: &Arc<Self>, id: &ProcessId) {
        let woken = self.wake_where(|other, proc| other == id || proc.completions);
        self.parks.session_turn_wakes.fetch_add(woken, std::sync::atomic::Ordering::Relaxed);
    }

    /// Put `id`'s mailbox, just marked running, on a scheduler's run queue.
    fn start(self: &Arc<Self>, id: ProcessId) {
        let to = self.place_of(&id);
        let run = self.proc_run(id);
        self.enqueue(run, to.map_or(0, |index| index + 1));
    }

    /// `id`'s mailbox as a runnable, ranked by the mailbox's own rank cell.
    fn proc_run(self: &Arc<Self>, id: ProcessId) -> super::scheduler::Ready {
        let to = self.place_of(&id);
        let rank = self.procs.with(&id, |proc| Arc::clone(&proc.rank)).unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicU8::new(RANK_LAST)));
        Arc::new(ProcRun { pool: Arc::downgrade(self), pool_id: self.id, id, place: to, rank })
    }

    /// [`Self::start`] for a mailbox a landed reply made ready: on a scheduler thread it runs there as soon as the turn
    /// that landed the reply ends (its run-next slot), on a controlled schedule's one-slot scheduler as on the shared one.
    /// Off the scheduler threads it is queued as any start is.
    fn start_next(self: &Arc<Self>, id: ProcessId) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let to = self.place_of(&id);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if self.threads() && super::scheduler::on_scheduler_thread() {
            let (schedulers, run) = self.driver(self.proc_run(id.clone()));
            match schedulers.run_next(run) {
                Ok(()) => ParkCounts::note(&self.parks.run_next),
                Err(run) => self.queue_on(&schedulers, run, to.map_or(0, |index| index + 1)),
            }
            return;
        }
        self.start(id);
    }

    /// The scheduler that runs this pool's mailboxes and `run` as it is handed to it: the process's shared scheduler, or,
    /// under a controlled schedule that picks, that schedule's one-slot scheduler with the schedule as its picker.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn driver(&self, run: super::scheduler::Ready) -> (Arc<super::scheduler::Schedulers>, super::scheduler::Ready) {
        match self.program.upgrade().and_then(|program| program.followed_schedule()).filter(|schedule| schedule.picks()) {
            Some(schedule) => (Arc::clone(schedule.scheduler()), schedule.picker(run)),
            None => (Arc::clone(super::scheduler::Schedulers::shared()), run),
        }
    }

    /// Put `run`, already as `schedulers` take it, on the run queue `home` names among this pool's.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn queue_on(&self, schedulers: &Arc<super::scheduler::Schedulers>, run: super::scheduler::Ready, home: usize) {
        let home = usize::try_from(self.id).unwrap_or_default().wrapping_mul(31).wrapping_add(home);
        if let Err(run) = schedulers.enqueue(run, home) {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, runnable = %run.label(), "no scheduler thread runs: a mailbox's messages run on the thread that sent them");
            self.offer_here(run);
        }
    }

    fn runner(&self) -> Option<Arc<dyn OwnerRunner>> {
        self.runner.read().upgrade()
    }

    pub(crate) fn threads(&self) -> bool {
        self.threads.load(std::sync::atomic::Ordering::Acquire)
    }

    fn serve(&self, runner: std::sync::Weak<dyn OwnerRunner>) {
        self.threads.store(runner.upgrade().is_none_or(|runner| runner.threads()), std::sync::atomic::Ordering::Release);
        *self.runner.write() = runner;
    }

    /// The pool's calling-thread run queue, while its runner lives and runs mailboxes there.
    pub(crate) fn with_here_queue<R>(&self, f: impl FnOnce(&super::scheduler::here::HereQueue) -> R) -> Option<R> {
        let runner = self.runner()?;
        runner.here_queue().map(f)
    }

    fn offer_here(&self, run: super::scheduler::Ready) {
        if self.with_here_queue(|queue| queue.offer(Arc::clone(&run))).is_none() {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, runnable = %run.label(), "no calling-thread queue serves this pool: its message is dropped");
            run.abandoned();
        }
    }

    /// Put `run` on the run queue `home` names among this pool's scheduler's. A pool no scheduler thread serves runs it on
    /// the calling thread, in the canonical order ([`super::scheduler::here`]).
    fn enqueue(self: &Arc<Self>, run: super::scheduler::Ready, home: usize) {
        if !self.threads() {
            let _ = home;
            self.offer_here(run);
            return;
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        {
            let (schedulers, run) = self.driver(run);
            self.queue_on(&schedulers, run, home);
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        {
            let _ = home;
            self.offer_here(run);
        }
    }

    /// Whether a turn of `session` waits on a call or a host ask, or its rest waits to run: the session is not quiet
    /// (EXEC-DIST-9).
    fn session_waits(&self, session: &str) -> bool {
        let who = ProcessId::viewer(session);
        let held = self.procs.with(&who, |proc| proc.occupied() || proc.queue.iter().any(|message| matches!(message, OwnerMessage::Continue(..)))).unwrap_or(false);
        held || self.parked.lock().turns.iter().any(|parked| parked.who == who && !parked.turn.abandoned)
    }

    /// The viewer sessions with an owner message waiting in some mailbox.
    fn sessions_with_mail(&self) -> std::collections::HashSet<String> {
        let mut sessions = std::collections::HashSet::new();
        self.procs.each(|_, proc| sessions.extend(proc.queue.iter().filter_map(|message| message.requesting_session().map(str::to_string))));
        sessions
    }

    /// Whether a parked turn holds the program's mailbox (P-058 L1).
    fn program_held(&self) -> bool {
        self.procs.with(&ProcessId::Program, |proc| proc.held > 0).unwrap_or(false)
    }

    /// The store call a called unit parked on `owner` holding `trait_name`'s instance `row` waits on, when work of
    /// `origin` serves that call: reaching the instance it waits on its own waiter (P-058 L2, cycle 4).
    fn instance_waits_on_this_store_call(&self, origin: &Origin, owner: &ProcessId, trait_name: &str, row: &str) -> Option<String> {
        let owner_name = self.row_owner(trait_name);
        self.procs
            .with(owner, |proc| proc.instances.iter().find(|held| *held.trait_name == *owner_name && held.row == row).and_then(|held| held.waits_on.clone()))
            .flatten()
            .filter(|frame| origin.part_of(&Work::Frame(Arc::from(frame.as_str()))))
    }

    /// The call `key` names ends refused (EXEC-CALL-1): whoever waits on it hears the refusal of the message it was
    /// waiting for, as a call of a dropped message does.
    fn refuse_call_of(&self, key: &str, why: String) {
        if let Some(program) = self.program.upgrade() {
            program.store_calls.fail_call(key, &super::call::Down::Refused(why));
            program.program_turn().end_store_call(key);
        }
    }

    /// Whether any owner has messages waiting or one running, or a scheduler is running a dispatch it was handed
    /// directly (a completion of its row's ask): the program has work no open call shows.
    fn busy(&self) -> bool {
        let mut any = false;
        self.procs.each(|_, proc| any |= proc.queued || !proc.queue.is_empty() || proc.asking > 0);
        if any || self.viewer_dispatches.open() > 0 {
            return true;
        }
        let parked = self.parked.lock();
        !parked.turns.is_empty() || parked.waking > 0
    }

    /// Whether what holds `proc` lets `message` run beside it: the one admission rule, of the scheduler's pick and of the
    /// wait-cycle test alike.
    fn admits_under_hold(&self, proc: &Proc, message: &OwnerMessage) -> bool {
        // What the thread answering an ask the process waits on sent (a dispatch, its continuation, every later piece of
        // either): the answer waits on it, as a call (EXEC-CONC-1, EXEC-CONC-3).
        if message.for_ask().is_some_and(|ask| proc.answering.contains(&ask)) {
            return true;
        }
        // The open firing an asked pass waits for, and the queued run of it, are what the answer waits on.
        if proc.asking > 0 && self.due_ticks.of(message).is_some_and(|firing| proc.waits_for_tick(&firing.tick)) {
            return true;
        }
        let (asking, hold) = (proc.asking > 0, proc.held > 0);
        match message {
            // A drop waits for every turn and ask of its process to end; the submit holds it releases itself.
            OwnerMessage::Drop { .. } => !asking && proc.held == proc.holds_made,
            // A turn waiting on host asks waits on nobody's caller: only its own rest runs (S9).
            OwnerMessage::Continue(turn, _) if asking => turn.asked.as_ref().is_some_and(Asked::holds),
            // The rest of a dispatch is its process's own next message: it runs whatever its owner's hold, which is its
            // own (P5-4, P-058 L1), and the process's other messages stay behind it in the mailbox until it has ended.
            OwnerMessage::Continue(turn, _) => !hold || turn.abandoned || turn.continuation.running || turn.viewer || turn.session_turn.is_some() || turn.asked.is_some(),
            // A call is always admitted, held or not: the turn holding its owner may be waiting on its caller (P-058 L1).
            // Only one to an instance a parked called unit holds waits (P-058 L2).
            OwnerMessage::Call(unit, _) => !asking && !proc.instances.iter().any(|held| *held.trait_name == *self.row_owner(unit.trait_name()) && held.row == unit.row()),
            // A held process runs only what its parked turn names: its rest, a call, an answering dispatch. The rest waits.
            OwnerMessage::Deliver(_) | OwnerMessage::Tick { .. } | OwnerMessage::Completion(_) | OwnerMessage::DueTick { .. } | OwnerMessage::EndSession { .. } | OwnerMessage::Dispatch(_) | OwnerMessage::Pass(_) | OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } => !asking && !hold,
        }
    }

    /// Whether `message` is part of work `proc` waits on and cannot run beside the wait (EXEC-CONC-14): it would wait on
    /// that work and that work on it.
    fn closes_cycle(&self, proc: &Proc, message: &OwnerMessage) -> bool {
        if (proc.waits.is_empty() && proc.answering.is_empty()) || !message.refusable() || self.admits_under_hold(proc, message) {
            return false;
        }
        proc.waits_on(&message.origin())
    }

    /// The first message of `id`'s mailbox, in arrival order, that can run now: a completion whose asking
    /// dispatch is still open is postponed and keeps its place ahead of later arrivals (Erlang's selective receive). A
    /// message of a process whose own message is parked on a call or a host ask is postponed the same way: a process's
    /// messages wait for it, and its siblings on the kernel run meanwhile. `facts` is what the queued completions wait
    /// on, `None` with no host. While a recording is followed, a message that records an entry waits for `replayed` too.
    fn runnable_at(&self, proc: &mut Proc, facts: Option<&CompletionFacts>, replayed: Option<&dyn Fn() -> bool>) -> Option<usize> {
        let mut met_completion = false;
        let at = proc.queue.iter().position(|message| {
            self.admits_under_hold(proc, message)
                && match message {
                    OwnerMessage::Completion(completion) => match facts {
                        Some(facts) => {
                            met_completion = true;
                            facts.of(completion) == Some(false)
                        }
                        None => true,
                    },
                    // Host work waiting for its process runs after an end of its session already sent, which a mount it
                    // carries then revives (EXEC-DIST-9).
                    OwnerMessage::HostRun { .. } => proc.starting == 0 && !proc.queue.iter().any(|message| matches!(message, OwnerMessage::EndSession { .. })),
                    _ => true,
                }
                && (!message.records() || replayed.is_none_or(|admits| admits()))
        });
        if met_completion {
            proc.completions = true;
        } else if at.is_none() {
            proc.completions = false;
        }
        at
    }

    /// Whether the recording this pool's program follows runs `id` next; a refusal is woken when the recording moves. A
    /// guest's pool follows none.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn replay_gate(&self, id: &ProcessId) -> Option<Box<dyn Fn() -> bool>> {
        if self.guest_name.read().is_some() {
            return None;
        }
        let schedule = self.program.upgrade()?.followed_schedule()?;
        let (program, id, pool, name) = (self.program.clone(), id.clone(), self.id, id.spelled());
        schedule.unpark(pool, &name);
        Some(Box::new(move || {
            let (program, id) = (program.clone(), id.clone());
            schedule.admits(pool, &name, move || {
                if let Some(program) = program.upgrade() {
                    program.owner_pool().wake_process(&id);
                }
            })
        }))
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn replay_gate(&self, _id: &ProcessId) -> Option<Box<dyn Fn() -> bool>> {
        None
    }

    /// Lock `slot`'s process and find its first runnable message; `None` once it is dead. Whether a completion waits is
    /// the program's and the host's to say, asked with no process lock held (EXEC-CONC-15). The last answer is `false`
    /// when nothing can run by facts a wake has since overtaken: the mailbox is not to go idle on them.
    fn lock_runnable<'p>(&self, id: &ProcessId, slot: &'p Slot, runner: Option<&Arc<dyn OwnerRunner>>) -> Option<(orbital_core_base::sync::MutexGuard<'p, Proc>, Option<usize>, bool)> {
        let mut facts = CompletionFacts::default();
        loop {
            let mut proc = slot.proc.lock();
            if proc.dead {
                return None;
            }
            let unread: Vec<(ProcessId, String)> = match runner {
                Some(_) => proc
                    .queue
                    .iter()
                    .filter_map(|message| match message {
                        OwnerMessage::Completion(completion) if facts.of(completion).is_none() => Some((completion.receiver.clone(), completion.key.clone())),
                        _ => None,
                    })
                    .collect(),
                None => Vec::new(),
            };
            if let (Some(runner), false) = (runner, unread.is_empty()) {
                facts.wakes.get_or_insert(proc.wakes);
                drop(proc);
                self.read_completion_facts(&mut facts, runner, unread);
                continue;
            }
            let replayed = self.replay_gate(id);
            let at = self.runnable_at(&mut proc, runner.is_some().then_some(&facts), replayed.as_deref());
            let current = at.is_some() || facts.wakes.is_none_or(|read| read == proc.wakes);
            return Some((proc, at, current));
        }
    }

    fn read_completion_facts(&self, facts: &mut CompletionFacts, runner: &Arc<dyn OwnerRunner>, unread: Vec<(ProcessId, String)>) {
        let session_waits = |session: &str| self.procs.slot(&ProcessId::viewer(session)).is_some_and(|session| session.held.load(std::sync::atomic::Ordering::Acquire) > 0);
        let program = self.program.upgrade();
        for (receiver, key) in unread {
            let waits = program.as_ref().is_some_and(|program| program.keyed_open(&receiver, &key)) || runner.completion_waits(&key, &session_waits);
            facts.read.push((receiver, key, waits));
        }
    }

    /// `message`, taken from its mailbox to run: a viewer's dispatch wakes the postponed completions when it ends.
    fn started(&self, mut message: OwnerMessage) -> OwnerMessage {
        if let OwnerMessage::Dispatch(dispatch) = &mut message {
            dispatch.reply.wake = Some(super::viewer_dispatch::WakeOnEnd::new(self.program.clone()));
        }
        message
    }

    /// Run up to `budget` of `id`'s messages, each the first that can run now ([`Self::runnable_at`]); answers whether one
    /// that can run is still waiting. A mailbox with none left is taken off the run queues until a send or a wake.
    fn drain_turn(self: &Arc<Self>, id: &ProcessId, budget: usize) -> TurnEnd {
        let to = self.place_of(id);
        for _ in 0..budget.max(1) {
            let runner = self.runner();
            let (next, postponed) = {
                let Some(slot) = self.procs.slot(id) else { return TurnEnd::Empty };
                let Some((mut proc, at, current)) = self.lock_runnable(id, &slot, runner.as_ref()) else { return TurnEnd::Empty };
                if !current {
                    return TurnEnd::More;
                }
                let taken = match at.and_then(|at| proc.take(at)) {
                    Some(message) => {
                        if let (OwnerMessage::Pass(_), Some(sent)) = (&message, proc.pass_sent_ns.take()) {
                            self.parks.store_call_pass_queue.since(sent);
                        }
                        Some(message)
                    }
                    None => {
                        proc.queued = false;
                        None
                    }
                };
                match taken {
                    Some(message) => (Some(self.started(message)), false),
                    None => {
                        let postponed = !proc.queue.is_empty();
                        drop(proc);
                        self.procs.retire(id);
                        (None, postponed)
                    }
                }
            };
            let Some(next) = next else {
                self.note_postponed(to, postponed);
                return TurnEnd::Empty;
            };
            self.run_taken(id, to, runner, next);
        }
        // A resume now at the front runs in this turn rather than behind the queue's other turns, at most
        // RUN_NEXT_STREAK of them, under a controlled schedule as under any scheduler.
        let mut resumed = 0;
        loop {
            let runner = self.runner();
            let (next, idle) = {
                let Some(slot) = self.procs.slot(id) else { return TurnEnd::Empty };
                let Some((mut proc, at, current)) = self.lock_runnable(id, &slot, runner.as_ref()) else { return TurnEnd::Empty };
                if !current {
                    return TurnEnd::More;
                }
                match at {
                    Some(at) if resumed < super::scheduler::RUN_NEXT_STREAK && YieldedTurn::resumes(&proc.queue[at]) => (proc.take(at).map(|message| self.started(message)), None),
                    Some(_) => return TurnEnd::More,
                    None => {
                        proc.queued = false;
                        let postponed = !proc.queue.is_empty();
                        drop(proc);
                        self.procs.retire(id);
                        (None, Some(postponed))
                    }
                }
            };
            if let Some(postponed) = idle {
                self.note_postponed(to, postponed);
                return TurnEnd::Empty;
            }
            let Some(next) = next else { return TurnEnd::More };
            resumed += 1;
            ParkCounts::note(&self.parks.run_in_turn);
            self.run_taken(id, to, runner, next);
        }
    }

    /// Run `next`, just taken from `to`'s mailbox.
    fn run_taken(self: &Arc<Self>, id: &ProcessId, to: Option<usize>, runner: Option<Arc<dyn OwnerRunner>>, next: OwnerMessage) {
        let (Some(kernel), Some(runner)) = (self.kernel(), runner) else { return };
        super::scheduler::note_message();
        // Taken once: a schedule followed while this message runs records neither its start nor its end.
        let tap = kernel.schedule_tap_at(to);
        let entry = next.recorded(id, tap.is_some() || self.record.is_on());
        let records = next.records();
        let budgeted = !matches!(next, OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. });
        let due = self.due_ticks.of(&next);
        let kind = match &next {
            OwnerMessage::Completion(_) => MessageKind::Completion,
            OwnerMessage::Continue(turn, _) if turn.completion => MessageKind::Completion,
            _ if due.as_ref().is_some_and(|firing| !firing.part) => MessageKind::DueTick,
            _ => MessageKind::Other,
        };
        let pass_call = match &next {
            OwnerMessage::Pass(pass) => Some(pass.call.clone()),
            _ => None,
        };
        let frame = next.runs_frame();
        let dispatches = !matches!(next, OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. });
        let began = (frame && matches!(next, OwnerMessage::Pass(_) | OwnerMessage::Continue(..))).then(super::scheduler::clock_ns);
        let turn_began = super::scheduler::clock_ns();
        let mailbox = self.tagged_mailbox_turn(to, kind, id.clone(), &next);
        let message_turn = kernel.mailbox_turn(Arc::clone(&mailbox));
        // A message that panics is dropped, a call's caller answered with the crash, and the mailbox goes on (R3).
        let ran = contained(|| {
            // The rest of a dispatch that was running when its session's end was asked ends whole (owner 2026-12-01); one
            // parked then was abandoned, and every message not yet begun is dropped.
            let dropped = match &next {
                OwnerMessage::Continue(turn, _) => turn.abandoned || next.session().is_some_and(|session| kernel.sessions.ended_sessions.read().contains_key(session)),
                // The end of a dispatch already run: its session's end drops it only once that end has happened.
                OwnerMessage::Answer { .. } => next.session().is_some_and(|session| kernel.sessions.ended_sessions.read().contains_key(session)),
                _ => next.session().is_some_and(|session| kernel.session_ended(session)),
            };
            if dropped {
                self.end_unrun(Some(&kernel),id, next, Unrun::SessionEnded);
                return None;
            }
            #[cfg(feature = "std")]
            if tap.is_some() {
                kernel.schedule_message_as(to, &entry);
            }
            self.record.note(to, &entry);
            // A cascade a message starts or continues yields at a unit boundary once its turn's budget is spent (P5-1b), and
            // parks on a call it must wait for (P-058 L1-L5, P5-3, P5-4).
            let turn = budgeted.then(|| super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN));
            Self::run_message(&kernel, &message_turn, &runner, next, self);
            Some(turn.as_ref().map_or(0, super::scheduler::TurnBudget::spent))
        });
        if let Err(cause) = &ran {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), message = %entry.point(), cause = %cause, "crashed: an owner's message panicked; it is dropped and the mailbox goes on");
            if dispatches {
                kernel.dispatch_crashed(cause, message_turn.take_crash());
            }
            // A pass that panicked inside its runner's turn was already failed when the turn's hold dropped.
            if let Some(call) = pass_call.filter(|call| !call.ready()) {
                kernel.program_turn().fail_driver_pass(&call, super::call::Down::Crashed(format!("store driver pass for ask {} panicked: {cause}", call.key())));
            }
            let sent_again = due.as_ref().filter(|firing| !firing.part).map(|firing| Restarted::Tick(firing.tick.0.clone(), firing.tick.1.clone()));
            if let Some(what) = sent_again.filter(|what| self.due_ticks.crashed(what)) {
                self.give_up(&what, cause);
            }
        }
        if let Some(began) = began {
            self.parks.store_call_pass_run.since(began);
        }
        let (rest, parked) = message_turn.rest();
        drop(message_turn);
        self.spare_mailbox_turn(mailbox);
        #[cfg(feature = "std")]
        if let (Ok(Some(units)), Some(tap)) = (&ran, tap.filter(|_| records)) {
            tap.record(super::process::RecordedEntry { units: Some(*units), parked: Some(parked), ..entry }, self.guest_name.read().is_none());
        }
        #[cfg(not(feature = "std"))]
        let _ = (entry, parked, records);
        // A deadline tick's rows stay due while its firing is open or a full mailbox holds it back, and a session past its
        // expiry stays while its own work runs: the clock looks again once that ends (G-ORBITAL-CORE-366).
        let firing_ended = self.firing_moved(self.due_ticks.ended(due, rest));
        let room = self.due_ticks.release_held_back();
        let session_quiet = matches!(id, ProcessId::Session(session) if kernel.session_lives.expired_unfreed(session));
        if firing_ended || room || session_quiet {
            kernel.wake_moved();
        }
        self.note_turn(to, turn_began);
    }


    /// The record of the turn that runs `next`: its works are its process's and the message's (EXEC-CONC-14).
    fn tagged_mailbox_turn(&self, to: Option<usize>, kind: MessageKind, process: ProcessId, next: &OwnerMessage) -> Arc<MailboxTurn> {
        let mut mailbox = self.mailbox_turn_for(to, kind, process, next.for_ask());
        if let Some(new) = Arc::get_mut(&mut mailbox) {
            new.origin.join(&next.origin());
            if let ProcessId::StoreCall(key) = &new.process {
                if let Some(program) = self.program.upgrade() {
                    new.origin.join(&program.store_calls.origin(key));
                }
            }
        }
        mailbox
    }

    /// The record of the next message a turn runs: one a finished message left, else a new one.
    fn mailbox_turn_for(&self, to: Option<usize>, kind: MessageKind, process: ProcessId, for_ask: Option<super::process_drive::AskId>) -> Arc<MailboxTurn> {
        let origin = self.process_origin(&process);
        let spare = self.spare_turns.lock().pop();
        if let Some(mut turn) = spare {
            if let Some(reused) = Arc::get_mut(&mut turn) {
                reused.to = to;
                reused.kind = kind;
                reused.process = process;
                reused.for_ask = for_ask;
                reused.origin = origin;
                *reused.crashed.get_mut() = 0;
                return turn;
            }
        }
        let mut turn = MailboxTurn::new(self.id, to, kind, process);
        if let Some(new) = Arc::get_mut(&mut turn) {
            new.for_ask = for_ask;
            new.origin = origin;
        }
        turn
    }

    /// Keep the record of a message no turn holds any more for the next message.
    fn spare_mailbox_turn(&self, turn: Arc<MailboxTurn>) {
        let mut turn = turn;
        if let Some(finished) = Arc::get_mut(&mut turn) {
            finished.origin = Origin::root();
            let mut spare = self.spare_turns.lock();
            if spare.len() < SPARE_MAILBOX_TURNS {
                spare.push(turn);
            }
        }
    }

    /// One message of kernel `to`'s mailboxes ran from `began` until now.
    fn note_turn(&self, to: Option<usize>, began: u64) {
        let slot = to.map_or(0, |index| index + 1);
        let mut turns = self.turns.lock();
        if turns.len() <= slot {
            turns.resize(slot + 1, TurnStats::default());
        }
        turns[slot].entries += 1;
        turns[slot].held_ns += super::scheduler::clock_ns().saturating_sub(began);
    }

    /// `what` crashed more often than the restart intensity allows (EXEC-TICK-10): it is never sent again, it is logged at
    /// error level and counted (`ticksGivenUp`), and the calls queued for its trait's units hear a named crash.
    fn give_up(&self, what: &Restarted, cause: &str) {
        let (name, waiters) = match what {
            Restarted::Tick(trait_name, tick) => {
                let down = format!("tick {tick} of {trait_name} crashed too often and is given up on: {cause}");
                let followers = self.due_ticks.book.lock().next.remove(&(trait_name.clone(), tick.clone())).unwrap_or_default();
                for message in followers {
                    if let OwnerMessage::DueTick { waiter: Some(waiter), .. } = message {
                        waiter.reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Crashed(down.clone()))));
                    }
                }
                let waiting = {
                    self.procs
                        .with(&ProcessId::Program, |proc| {
                            let (waiting, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut proc.queue).into_iter().partition(|message| matches!(message, OwnerMessage::Call(unit, _) if unit.trait_name() == trait_name.as_str()));
                            proc.queue = kept.into();
                            proc.refresh_rank();
                            waiting
                        })
                        .unwrap_or_default()
                };
                (format!("{trait_name}:{tick}"), waiting.into_iter().map(|message| (message, down.clone())).collect::<Vec<_>>())
            }
        };
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, tick = %name, cause, waiters = waiters.len(), "crashed too often: a restarted tick is given up on and is no longer sent");
        for (message, down) in waiters {
            if let OwnerMessage::Call(_, call) = message {
                call.end(super::call::Down::Crashed(down));
            }
        }
    }

    /// A scheduler's mailbox went idle holding messages that wait for their process: recorded in the schedule its kernel
    /// follows.
    fn note_postponed(&self, to: Option<usize>, postponed: bool) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some(kernel) = self.kernel().filter(|_| postponed && to.is_some()) {
            kernel.schedule_note_as(to, "mailbox-postponed");
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let _ = (to, postponed);
    }

    /// Run a host's `work` as the message in hand, in `context`, on a turn that takes its process's hold as a host's does.
    fn run_host_work(&self, in_turn: &crate::kernel::Turn<'_>, context: &Arc<super::viewer_dispatch::RunContext>, kind: MessageKind, work: HostWork) {
        let record = self.mailbox_turn_for(in_turn.mailbox().and_then(|mailbox| mailbox.to), kind, in_turn.mailbox().map_or(ProcessId::Program, |mailbox| mailbox.process.clone()), admitted_for(in_turn));
        let mut record = record;
        if let (Some(new), Some(in_hand)) = (Arc::get_mut(&mut record), in_turn.mailbox()) {
            new.origin = in_hand.origin.clone();
        }
        let turn = in_turn.message_context_sibling(context).in_message(Some(Arc::clone(&record)));
        let _envelope = turn.enter_context(context);
        work(&turn);
        drop(_envelope);
        drop(turn);
        self.spare_mailbox_turn(record);
    }

    /// Run one message `kernel`'s mailbox handed it.
    fn run_message(kernel: &Arc<RuntimeKernel>, in_turn: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, next: OwnerMessage, pool: &OwnerPool) {
        let frame = next.runs_frame();
        let next = match next {
            // A store driver's first pass runs on its row kernel, in bounded turns that park on the calls it waits for,
            // apart from the detachment of whoever asked (P-058 L5).
            OwnerMessage::Pass(pass) => {
                in_turn.message_context_sibling(&pass.context).run_driver_pass(in_turn, *pass, runner);
                return;
            }
            OwnerMessage::HostRun { work, context, kind, .. } => {
                pool.run_host_work(in_turn, &context, kind, work);
                return;
            }
            OwnerMessage::Drop { id, done } => {
                kernel.drop_now(&id, done);
                return;
            }
            OwnerMessage::Answer { answer, context } => {
                pool.run_host_work(in_turn, &context, MessageKind::HostRun, Box::new(move |turn| answer.run(turn)));
                return;
            }
            // A due tick runs as the pass ran it, not detached and not in place, in bounded turns that park on a call it
            // must wait for (P-058 L4).
            OwnerMessage::DueTick { trait_name, tick, waiter, asked_by_host, context } => {
                let event = orbital_core_base::bus_event::tick_event_key(&tick);
                match in_turn.sibling(Arc::clone(&context)).start_due_tick(&trait_name, &tick) {
                    Ok(progress) => kernel.drive_due_tick(in_turn, runner, (&trait_name, &event), progress, waiter, asked_by_host),
                    Err(error) => {
                        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, error = %error, "a due tick could not start");
                        if let Some(waiter) = waiter {
                            waiter.reply.send(Err(error));
                        }
                    }
                }
                return;
            }
            // A viewer's dispatch runs as the host's request thread ran it, in the viewer's own thread state: not in place,
            // its own detachment, bounded turns (P5-3).
            OwnerMessage::Dispatch(message) => {
                ParkCounts::note(&pool.parks.viewer_dispatches);
                let began = super::scheduler::clock_ns();
                pool.viewer_dispatches.times.queue.since(message.reply.sent_ns);
                let super::viewer_dispatch::ViewerMessage { dispatch, thread, reply, .. } = *message;
                kernel.run_viewer_message(in_turn, runner, dispatch, thread, reply);
                pool.viewer_dispatches.times.run.since(began);
                return;
            }
            OwnerMessage::Continue(mut turn, _) if turn.viewer => {
                let began = super::scheduler::clock_ns();
                if let Some(resume) = turn.resume.take() {
                    pool.parks.resumed(&resume);
                    let answered = RuntimeKernel::parked_reply_ready(&turn.continuation);
                    if !answered && turn.asked.is_none() {
                        ParkCounts::note(&pool.parks.not_ready);
                    }
                }
                if turn.abandoned {
                    tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of an abandoned viewer's dispatch dropped");
                    in_turn.program_sibling().end_abandoned(*turn);
                    return;
                }
                drop(turn.session_turn.take());
                kernel.continue_held(in_turn, runner, *turn);
                pool.viewer_dispatches.times.run.since(began);
                return;
            }
            other => other,
        };
        {
            // A completion sets its own scope from who asked; every other message is nobody's answer.
            let entered = match &next {
                OwnerMessage::Tick { context, .. } | OwnerMessage::EndSession { context, .. } => in_turn.message_context_sibling(context),
                _ => in_turn.program_sibling(),
            };
            let _detached = (!frame && !matches!(next, OwnerMessage::Completion(_))).then(|| entered.enter_detached());
            let mut chain = None;
            let started = match next {
                OwnerMessage::Continue(mut turn, _) => {
                    if let Some(resume) = turn.resume.take() {
                        pool.parks.resumed(&resume);
                        let answered = RuntimeKernel::parked_reply_ready(&turn.continuation);
                        if !answered && turn.asked.is_none() {
                            ParkCounts::note(&pool.parks.not_ready);
                        }
                    }
                    if turn.abandoned {
                        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of an abandoned cascade dropped");
                        in_turn.program_sibling().end_abandoned(*turn);
                        return;
                    }
                    if !frame {
                        drop(turn.session_turn.take());
                    }
                    kernel.continue_held(in_turn, runner, *turn);
                    return;
                }
                OwnerMessage::Completion(completion) => {
                    runner.run_completion(kernel, in_turn, completion, true);
                    return;
                }
                OwnerMessage::Call(unit, call) => {
                    kernel.run_called_unit(in_turn, &entered, *unit, call, runner);
                    return;
                }
                OwnerMessage::Deliver(mut sent) => {
                    let first = (sent.trait_name().to_string(), sent.row().to_string(), sent.event().to_string());
                    chain = sent.ticket.take();
                    (first, entered.start_crossing(*sent))
                }
                OwnerMessage::Tick { trait_name, tick, rows, .. } => {
                    let first = (trait_name.clone(), rows.first().map(|r| r.1.clone()).unwrap_or_default(), orbital_core_base::bus_event::tick_event_key(&tick));
                    let started = entered.start_tick_rows(&trait_name, &tick, &rows);
                    (first, started)
                }
                OwnerMessage::Dispatch(_) | OwnerMessage::DueTick { .. } | OwnerMessage::Pass(_) | OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } | OwnerMessage::Drop { .. } => return,
                OwnerMessage::EndSession { session, ended, .. } => {
                    if let Err(ended) = kernel.end_session_now(&session, ended) {
                        kernel.mail_end_session(&session, ended);
                    }
                    return;
                }
            };
            match started {
                ((trait_name, row, event), Ok(progress)) => kernel.drive_owned(in_turn, runner, (&trait_name, &row, &event), progress, chain),
                ((trait_name, _, event), Err(error)) => tracing::error!(trait_name, event, error = %error, "an owner could not start a message it was sent"),
            }
        }
    }
}

impl RuntimeKernel {
    /// Hand program-wide rows to scheduler kernels from now on, their dispatches run by `runner` (EXEC-CONC-10). The
    /// schedulers are made the first time a row needs one.
    pub fn serve_owners(self: &Arc<Self>, runner: std::sync::Weak<dyn OwnerRunner>) {
        self.io.set_rows_in_kernel(runner.upgrade().is_some_and(|runner| runner.kernel_answers()));
        self.owners.serve(runner.clone());
        // A replaced handle is dropped once its guard is released (EXEC-CONC-15).
        let replaced = self.owner_runner.write().replace(runner);
        drop(replaced);
        *self.self_ref.write() = Some(Arc::downgrade(self));
    }

    /// Give a kernel no host drives its Program mailbox, run on the calling-thread scheduler (EXEC-CONC-2): from now on a
    /// host's dispatch is a message to its process, bounded at [`UNITS_PER_TURN`] units a turn, and the caller drains until
    /// the reply lands. A kernel a host already serves keeps that host.
    pub fn serve_here(self: &Arc<Self>) {
        if self.owner_runner.read().is_some() {
            return;
        }
        self.serve_with(super::here_runner::HereRunner::on(Some(Default::default())));
    }

    /// Serve this guest's mailboxes on `opener`'s scheduler, named `name` there (EXEC-CONC-7): its own queue
    /// gives way to the opener's calling-thread queue, or to the scheduler threads that run the opener.
    pub(crate) fn serve_as_guest_of(self: &Arc<Self>, opener: &RuntimeKernel, name: &str) -> Result<(), KernelError> {
        let queue = match opener.owners.threads() {
            true => None,
            false => {
                let shared = opener.here_runner.get().and_then(|runner| runner.shared_queue());
                let served = shared.filter(|queue| opener.owners.with_here_queue(|served| std::ptr::eq(served, &**queue)) == Some(true));
                let Some(served) = served else {
                    let opened_by = opener.owners.guest_name.read().as_ref().map_or_else(|| format!("the program kernel of pool {}", opener.owners.id()), |guest| format!("the guest {guest}"));
                    return Err(KernelError::Internal(format!("guest {name}: its opener, {opened_by}, runs its mailboxes on the calling thread on a queue no guest can share")));
                };
                Some(served)
            }
        };
        *self.owners.guest_name.write() = Some(Arc::from(name));
        self.serve_with(super::here_runner::HereRunner::on(queue));
        Ok(())
    }

    fn serve_with(self: &Arc<Self>, runner: super::here_runner::HereRunner) {
        let runner = Arc::new(runner);
        let replaced = self.here_runner.take();
        self.here_runner.set(Some(Arc::clone(&runner)));
        let runner: Arc<dyn OwnerRunner> = runner;
        self.serve_owners(Arc::downgrade(&runner));
        drop(replaced);
    }

    /// What each owner's mailbox turns have cost (EXEC-CONC-10): the program kernel's and each scheduler's, for the host's
    /// report.
    pub(crate) fn turn_stats(&self) -> Vec<(String, TurnStats)> {
        let pool = &self.owners;
        let stats = pool.turns.lock();
        let at = |slot: usize| stats.get(slot).copied().unwrap_or_default();
        let mut out = vec![("program".to_string(), at(0))];
        out.extend((0..pool.place_ids.len()).map(|index| (format!("scheduler-{index}"), at(index + 1))));
        out
    }

    /// Messages waiting across the owner pool's mailboxes, each mailbox locked in turn.
    pub(crate) fn waiting_messages(&self) -> usize {
        let pool = &self.owners;
        let mut total = 0;
        pool.procs.each(|_, proc| total += proc.queue.len() + proc.opener_mail.len());
        total
    }

    /// The steps each place ran, by trait and event: (owner, trait, event, count, wall nanoseconds).
    pub(crate) fn step_costs(&self) -> Vec<(String, String, String, u64, u64)> {
        let mut out: Vec<(String, String, String, u64, u64)> = self
            .step_costs
            .iter()
            .flat_map(|shard| {
                let shard = shard.lock();
                shard
                    .iter()
                    .flat_map(|(place, by_trait)| by_trait.iter().flat_map(move |(trait_name, by_event)| by_event.iter().map(move |(event, (count, ns))| (owner_label(*place), trait_name.clone(), event.clone(), *count, *ns))))
                    .collect::<Vec<_>>()
            })
            .collect();
        out.sort_by_key(|row| std::cmp::Reverse(row.4));
        out
    }



    /// Hand `run`, a host's answer to a keyed ask, to `owner`'s mailbox, so it runs after the message that owner has in
    /// hand and in arrival order with its others; the answer to an ask a store driver's `frame` made goes to that frame's
    /// mailbox (EXEC-STORE-4), behind the pass that asked.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn mail_completion(&self, owner: ProcessId, run: OwnerCompletion) {
        let pool = self.owner_pool();
        pool.mail(owner, OwnerMessage::Completion(run));
        if !pool.threads() {
            let _ = pool.with_here_queue(|queue| queue.settle());
        }
    }

    /// The rest of a cascade this kernel's turn yielded runs as this owner's next turn, ahead of its other mail (P5-1b).
    pub(crate) fn continue_owner_turn(&self, message: &super::Turn<'_>, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        let who = message.running_process();
        message.note_rest(turn.continuation.dispatch_id(), false);
        self.owners.send_front(who, Box::new(turn), admitted_for(message), Deposit::Next);
    }

    /// The rest of store ask `frame`'s pass, which its turn yielded, runs as the frame's next turn (P5-1b).
    pub(crate) fn continue_store_call_turn(&self, message: &super::Turn<'_>, frame: &str, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        self.owners.send_front(ProcessId::store_call(frame), Box::new(turn), None, Deposit::Next);
    }

    /// The yielded cascades waiting for their owner's or frame's next turn.
    pub(crate) fn yielded_turn_count(&self) -> usize {
        let pool = &self.owners;
        let mut total = 0;
        pool.procs.each(|_, proc| total += proc.queue.iter().filter(|message| matches!(message, OwnerMessage::Continue(..))).count());
        total
    }

    /// Run the first pass of a store ask's driver as the first message of the ask's frame mailbox (EXEC-STORE-4), so every
    /// completion of the frame's asks runs after the pass has ended; the mailbox steps on the row kernel the frame's key
    /// chose.
    pub(crate) fn send_driver_pass(&self, pass: super::store_park::DriverPass) {
        let pool = self.owner_pool();
        let frame = ProcessId::store_call(pass.call.key());
        pool.mail(frame, OwnerMessage::Pass(Box::new(pass)));
    }


    /// The store calls with messages waiting or running in their own mailbox.
    pub(crate) fn store_call_mailbox_count(&self) -> usize {
        let pool = &self.owners;
        let mut total = 0;
        pool.procs.each(|id, _| total += usize::from(id.is_store_call()));
        total
    }

    /// Whether an owner kernel has a message waiting or running (EXEC-CONC-10): a host that ends a program once it is
    /// idle counts this as work in flight, as it counts an open call.
    pub fn owner_work_in_flight(&self) -> bool {
        let pool = &self.owners;
        pool.busy()
    }

    /// Send `session`'s end to its scheduler's mailbox (EXEC-DIST-9), past the bound: an end is never refused. `false`
    /// once the host that served the kernel stopped: it ends where it is.
    pub(crate) fn send_end_session(&self, session: &str) -> bool {
        let sent = self.mail_end_session(session, None);
        if sent {
            // Inside a turn this runs nothing: the drain the turn is in takes the end.
            self.settle_host_work();
        }
        sent
    }

    /// Send `session`'s end without waiting or draining for it: the slot says when it has run. `None` once the host that
    /// served the kernel stopped.
    pub(crate) fn post_end_session(&self, session: &str) -> Option<Arc<super::call::CallSlot<()>>> {
        let (slot, callee) = end_session_call(session);
        self.mail_end_session(session, Some(callee)).then_some(slot)
    }

    fn mail_end_session(&self, session: &str, ended: Option<super::call::Callee<()>>) -> bool {
        let pool = self.owner_pool();
        // A dispatch of the session parked on a call is dropped now, as a message to an ended owner is (P5-4).
        if ended.is_none() {
            pool.abandon_parked_of(session);
        }
        if pool.runner().is_none() {
            return false;
        }
        let to = Some(pool.session_scheduler(session));
        let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(Some(Arc::from(session))));
        pool.send_past_bound(to, OwnerMessage::EndSession { session: session.to_string(), ended, context });
        true
    }

    /// A host dropped the parked dispatch of `session` whose process hold kept the session's end queued: on the calling-thread
    /// scheduler the end runs only when a thread drains, so the host drains it now. Nothing is dropped or waited for beyond
    /// the end already asked for.
    pub fn run_session_end(&self, session: &str) {
        if !super::scheduler::here::in_turn() {
            // Nothing to return it in: the diverged recording still refuses the next drain.
            let _ = super::scheduler::host_wait::drain_here_until(self.owner_pool(), || self.queued_session_ends(session).is_empty() && !self.session_lives.end_asked(session));
        }
    }

    /// How many messages the program's mailbox holds waiting for their turn.
    pub fn queued_program_messages(&self) -> usize {
        self.owners.procs.with(&ProcessId::Program, |proc| proc.queue.len()).unwrap_or(0)
    }

    /// The ends of `session` its scheduler's mailbox holds, in mailbox order: `true` for one a host's thread waits on.
    pub fn queued_session_ends(&self, session: &str) -> Vec<bool> {
        let pool = &self.owners;
        pool.procs
            .with(&ProcessId::viewer(session), |proc| {
                proc.queue
                    .iter()
                    .filter_map(|message| match message {
                        OwnerMessage::EndSession { session: queued, ended, .. } if queued == session => Some(ended.is_some()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A tick pass found `tick` of `trait_name` due (P-058 L4): it is sent to the program's mailbox as a message of its
    /// own, in the order the pass found it, and fires there in the program session. A tick whose last firing is still
    /// queued or running is not sent again, and one a full mailbox refuses is dropped and counted; neither waits.
    pub fn send_due_tick(&self, trait_name: &str, tick: &str) -> DueTickSent {
        self.send_due_tick_waited(trait_name, tick, None)
    }

    /// [`Self::send_due_tick`] for a host's own pass that wants what the tick moved: the same message, its program
    /// session's outcomes answered once that dispatch ends, and the whole firing ended before this returns on the
    /// calling-thread scheduler. `lineage` is the route mount the asking work holds open while the tick runs.
    pub fn fire_due_tick(&self, trait_name: &str, tick: &str, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> (DueTickSent, Option<Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>>) {
        let (sent, reply) = self.post_fired_tick(trait_name, tick, lineage);
        (sent, reply.map(super::viewer_dispatch::ViewerReply::wait))
    }

    /// Hand the due `tick` of `trait_name` to another kernel that runs it (a `.lolo` kernel): booked open as a firing is,
    /// so it is handed once until [`Self::tick_handed_back`]; false while its last firing is still open.
    pub fn hand_tick_out(&self, trait_name: &str, tick: &str) -> bool {
        self.owners.due_ticks.hand_out((trait_name.to_string(), tick.to_string()))
    }

    /// The firing of a tick [`Self::hand_tick_out`] handed out has ended, whether it ran or failed.
    pub fn tick_handed_back(&self, trait_name: &str, tick: &str) {
        let pool = self.owner_pool();
        let step = pool.due_ticks.handed_back(&(trait_name.to_string(), tick.to_string()));
        if pool.firing_moved(step) {
            self.wake_moved();
        }
    }

    /// [`Self::fire_due_tick`] posted, not waited for: a host fires every due tick, then waits on their replies.
    pub fn post_fired_tick(&self, trait_name: &str, tick: &str, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        self.post_waited_tick(trait_name, tick, WaitedTick { lineage, for_ask: None, asked_by_host: None, report: false, origin: Origin::root() })
    }

    fn post_waited_tick(&self, trait_name: &str, tick: &str, waited: WaitedTick) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        let WaitedTick { lineage, for_ask, asked_by_host, report, origin } = waited;
        let pool = self.owner_pool();
        let (reply, waiting) = pool.viewer_dispatches_reply_to();
        let waiter = Box::new(DueWaiter { reply, _ticket: lineage.as_ref().map(|lineage| lineage.ticket()), for_ask, report, origin });
        match self.send_due_tick_asked(trait_name, tick, Some(waiter), asked_by_host, Deposit::Bounded) {
            DueTickSent::Sent => (DueTickSent::Sent, Some(waiting)),
            sent => (sent, None),
        }
    }

    /// [`Self::fire_due_tick`] for a host that answers the tick's asks itself (the embedded server): its turn parks on them
    /// under `token`, and the reply lands once the firing ends; `None` when the tick was not sent.
    pub(crate) fn post_due_tick(&self, trait_name: &str, tick: &str, token: u64, from: Option<&crate::kernel::Turn<'_>>) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        let pool = self.owner_pool();
        let (reply, waiting) = pool.viewer_dispatches_reply_to();
        let waiter = Box::new(DueWaiter { reply, _ticket: None, for_ask: None, report: false, origin: from.map_or_else(Origin::root, |turn| turn.origin()) });
        let how = from.map_or(Deposit::Bounded, |turn| turn.deposit_for(pool, &ProcessId::Program));
        match self.send_due_tick_asked(trait_name, tick, Some(waiter), Some(token), how) {
            DueTickSent::Sent => (DueTickSent::Sent, Some(waiting)),
            sent => (sent, None),
        }
    }

    fn send_due_tick_waited(&self, trait_name: &str, tick: &str, waiter: Option<Box<DueWaiter>>) -> DueTickSent {
        self.send_due_tick_asked(trait_name, tick, waiter, None, Deposit::Bounded)
    }

    fn send_due_tick_asked(&self, trait_name: &str, tick: &str, waiter: Option<Box<DueWaiter>>, asked_by_host: Option<u64>, how: Deposit) -> DueTickSent {
        let pool = self.owner_pool();
        let key = (trait_name.to_string(), tick.to_string());
        if pool.due_ticks.is_given_up(&Restarted::Tick(key.0.clone(), key.1.clone())) {
            return DueTickSent::GivenUp;
        }
        // No instant here: the tick's run reads the host's clock inside its own turn, where a crash of that read is contained.
        let armed = pool.due_ticks.book.lock().armed.get(&key).and_then(std::sync::Weak::upgrade);
        let context = Arc::new(super::viewer_dispatch::RunContext::default().in_lineage(armed));
        // Only an asked pass's waiter reports: its tick runs after an open firing instead of being coalesced into it.
        let follows = waiter.as_ref().is_some_and(|waiter| waiter.report);
        let message = OwnerMessage::DueTick { trait_name: key.0.clone(), tick: key.1.clone(), waiter, asked_by_host, context };
        // An open firing keeps its chain count: only a tick with none open is booked.
        {
            let mut book = pool.due_ticks.book.lock();
            if book.open.contains_key(&key) {
                if follows {
                    book.next.entry(key).or_default().push_back(message);
                    return DueTickSent::Sent;
                }
                drop(book);
                pool.due_ticks.coalesced.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return DueTickSent::Coalesced;
            }
            book.open.insert(key.clone(), 1);
        }
        let sent = pool.mail_as(pool.process_of(None, &message), message, how);
        if let Err(Turned::Cycle) = sent {
            return DueTickSent::SelfWait;
        }
        if sent.is_ok() {
            // A host holding a token serves through its own drive.
            if asked_by_host.is_none() && !super::scheduler::here::in_turn() {
                // The tick was sent whether or not the drain ran it: `Sent` is all this answers.
                let _ = super::scheduler::host_wait::drain_here_until(pool, || !pool.due_ticks.book.lock().open.contains_key(&key));
            }
            return DueTickSent::Sent;
        }
        let followers = {
            let mut book = pool.due_ticks.book.lock();
            book.open.remove(&key);
            book.held_back.insert(key.clone());
            book.next.remove(&key).unwrap_or_default()
        };
        // Queued behind the refused firing meanwhile: they hear the refusal too.
        for message in followers {
            if let OwnerMessage::DueTick { waiter: Some(waiter), .. } = message {
                waiter.reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Refused(refused_text()))));
            }
        }
        pool.due_ticks.any_held_back.store(true, std::sync::atomic::Ordering::Release);
        pool.due_ticks.refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, tick, bound = MAILBOX_BOUND, "the program's mailbox is full: a due tick is dropped");
        DueTickSent::Refused
    }

    /// Whether the host's `.lolo` driver runs the due `tick` of `trait_name`, and now holds it ([`OwnerRunner::hold_due_tick_for_driver`]).
    pub(crate) fn hold_due_tick_for_driver(&self, trait_name: &str, tick: &str) -> bool {
        self.owners.runner().is_some_and(|runner| runner.hold_due_tick_for_driver(trait_name, tick))
    }

    /// Whether a due tick sent to the program's mailbox has not ended yet.
    pub fn due_ticks_open(&self) -> bool {
        !self.owners.due_ticks.book.lock().open.is_empty()
    }

    /// Whether `(trait_name, tick)` fires now: not while a firing of it is open, after it was given up, or while the
    /// program's full mailbox holds it back.
    pub(crate) fn due_tick_held(&self, trait_name: &str, tick: &str) -> bool {
        self.owners.due_ticks.is_held(&(trait_name.to_string(), tick.to_string()))
    }

    /// The due ticks sent and not yet ended, the firings coalesced or refused (P-058 L4), and the deliveries and ticks a full
    /// mailbox refused (`sendsRefused`).
    pub(crate) fn due_tick_tables(&self) -> Vec<(&'static str, usize)> {
        let pool = &self.owners;
        let (mut tables, refused, given_up) = (pool.due_ticks.tables(), pool.sends_refused.load(std::sync::atomic::Ordering::Relaxed), pool.due_ticks.ticks_given_up.load(std::sync::atomic::Ordering::Relaxed));
        tables.push(("sendsRefused", usize::try_from(refused).unwrap_or(usize::MAX)));
        tables.push(("ticksGivenUp", usize::try_from(given_up).unwrap_or(usize::MAX)));
        tables.extend(self.postponed_tables());
        tables
    }

}

impl crate::kernel::Turn<'_> {
    /// The mailbox message this turn runs, when this kernel's pool is the one it belongs to.
    pub(crate) fn own_mailbox(&self) -> Option<&Arc<MailboxTurn>> {
        self.mailbox().filter(|mailbox| mailbox.pool == self.kernel().owners.id())
    }

    /// The works this turn is part of (EXEC-CONC-14): those of the mailbox message it runs, else those of the parked turn
    /// whose ask it answers; a turn of neither is part of none. Another pool's works are never read: its keys are its own.
    /// A message admitted for an ask is part of that ask.
    pub(crate) fn origin(&self) -> Origin {
        if let Some(mailbox) = self.own_mailbox() {
            return match mailbox.for_ask {
                Some(ask) if !mailbox.origin.part_of(&Work::Ask(ask)) => mailbox.origin.also(Work::Ask(ask)),
                _ => mailbox.origin.clone(),
            };
        }
        let pool = &self.kernel().owners;
        self.answered().filter(|answering| answering.pool() == Some(pool.id())).and_then(|answering| pool.asker_origin(answering.ask())).unwrap_or_else(Origin::root)
    }

    /// Whether this turn answers a host ask of a mailbox message it runs, in a raw start that holds that message's turn
    /// (owner 2026-12-01): a synchronous frame that cannot park, so it may not wait on or call another process.
    pub(crate) fn nested_here(&self) -> bool {
        self.answering_in_turn()
    }

    /// Whether this turn runs inside a host's answer to an ask of a mailbox message or parked turn of this pool: an entry it
    /// makes now holds that message's turn, so it is nested in place and may not wait on or call another process.
    fn answering_in_turn(&self) -> bool {
        self.answered().is_some_and(|answering| answering.pool() == Some(self.kernel().owners.id()) && answering.dispatch_id().is_some())
    }

    /// Mark the process whose message this turn runs as waiting on the host's synchronous answer `ask`, until the guard
    /// drops; `None` off a scheduler turn.
    pub(crate) fn answering_host(&self, ask: super::process_drive::AskId) -> Option<HostAnswering> {
        let pool = &self.kernel().owners;
        let process = self.own_mailbox()?.process.clone();
        pool.procs.with_or_new(&process, |proc| proc.answering.push(ask));
        Some(HostAnswering { pool: Arc::clone(pool), process, ask })
    }

    /// The refusal the host that is answering `process`'s ask hears when it sends to that same process: its wait on
    /// the process would be its own answer's wait (EXEC-CALL-1). Any other sender queues in the process's mailbox.
    fn refuse_wait_on_answering(&self, pool: &Arc<OwnerPool>, process: &ProcessId) -> Option<super::viewer_dispatch::ViewerReply> {
        let ask = self.answered()?.ask();
        if !pool.procs.with(process, |proc| proc.answering.contains(&ask)).unwrap_or(false) {
            return None;
        }
        let (reply, waiting) = pool.viewer_dispatches.reply_to(&pool.program);
        let why = format!("process {process:?} waits on the host's answer to its ask: a host's wait on it would wait on its own answer");
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?process, "owner:host-wait-on-answering-process-refused");
        reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Refused(why))));
        Some(waiting)
    }

    /// `session`'s turn, kept while its dispatch parks on a call (P5-4): its turn ends, so the mailbox goes on.
    pub(crate) fn hold_session_turn(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let (Some(session), Some(_)) = (session, self.owner_index()) else { return None };
        Some(self.kernel().owners.hold(ProcessId::viewer(session)))
    }

    /// The process whose message this turn runs on this kernel; the program's for a turn of no message.
    pub(crate) fn running_process(&self) -> ProcessId {
        self.own_mailbox().map_or(ProcessId::Program, |mailbox| mailbox.process.clone())
    }

    /// The process a turn of this kernel's mailbox that parks on a call holds until its rest runs (P-058 L1): its session
    /// on a session kernel (none without one), else the program or the row whose message it runs.
    fn running_in_pool(&self) -> Option<ProcessId> {
        self.own_mailbox().map(|mailbox| mailbox.process.clone())
    }

    pub(crate) fn hold_parked_owner(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let pool = &self.kernel().owners;
        // At a session place the hold is the viewer's process, and a turn with no viewer holds nothing.
        let process = match self.owner_index() {
            Some(index) if index < pool.sessions && matches!(self.running_in_pool(), None | Some(ProcessId::Session(_))) => ProcessId::viewer(session?),
            _ => self.running_process(),
        };
        Some(pool.hold(process))
    }

    /// [`Self::hold_parked_owner`] for a turn that parks, and, for a called unit's (`instance`), that unit's own instance
    /// besides (P-058 L2): a call to it waits too, so its replay steps the state it suspended on. `waits_on` is the store
    /// call it parks on. A host's answer's route parked inside a step on its store read holds its own site the same way.
    pub(crate) fn hold_parked_turn(&self, session: Option<&str>, instance: Option<(String, String)>, waits_on: Option<&str>) -> Option<SessionCallTurn> {
        let mut held = self.hold_parked_owner(session)?;
        let strict = match (instance, &held.process, waits_on) {
            (Some((trait_name, row)), _, _) => Some((self.kernel().row_owner(&trait_name).to_string(), row)),
            (None, ProcessId::Row(trait_name, row), Some(_)) if self.mailbox().is_some_and(|mailbox| mailbox.kind == MessageKind::Completion) => Some((trait_name.to_string(), row.to_string())),
            _ => None,
        };
        if let Some((trait_name, row)) = strict {
            held.pool.procs.with_or_new(&held.process, |proc| proc.instances.push(HeldInstance { trait_name: trait_name.clone(), row: row.clone(), waits_on: waits_on.map(str::to_string) }));
            held.instance = Some((trait_name, row));
        }
        Some(held)
    }

    /// Whether a dispatch on this kernel that must wait on a store call parks instead (P5-4, P-058 L1): it runs as a
    /// message of this kernel's own mailbox driven through its runner's turn (a viewer's dispatch, a delivery, a tick, a
    /// called unit or the rest of one), in that message's turn armed to park, outside any unit or host answer. A dispatch
    /// nested in place, a completion, a store call's work and a dispatch a host's thread drives wait in place.
    pub(crate) fn parks_here(&self) -> bool {
        super::scheduler::turn_parks() && self.own_mailbox().is_some_and(|mailbox| mailbox.to == self.owner_index())
    }
}

impl RuntimeKernel {
    /// Park `turn`, whose dispatch waits on `requests`, host asks a scheduler thread does not answer in place (S9, one way
    /// to wait): its process keeps its turn, the asks are answered `on` its thread in the turn's own scope, and the turn
    /// goes to the front of its mailbox with the replies.
    pub(crate) fn park_on_host_asks(&self, message: &super::Turn<'_>, mut turn: YieldedTurn, frame: Option<String>, requests: Vec<crate::resumable::PendingRequest>, on: AnswerOn) {
        let pool = Arc::clone(&self.owners);
        let who = frame.map_or_else(|| message.running_process(), |frame| ProcessId::store_call(&frame));
        let kernel = self.self_ref.read().clone().and_then(|own| own.upgrade());
        pool.procs.with_or_new(&who, |proc| proc.asking += 1);
        let hold = AskingHold { pool: Arc::clone(&pool), process: who.clone() };
        turn.origin.join(&message.origin());
        turn.parked_ns = super::scheduler::clock_ns();
        ParkCounts::note(&pool.parks.on_host_asks);
        // A due tick's chain goes on as this turn's rest: the tick stays open until that rest ends.
        message.note_rest(turn.continuation.dispatch_id(), true);
        let pool_id = pool.id();
        let ask = super::process_drive::AskId::mint();
        let asked = super::process_drive::Answering::of(ask, turn.continuation.dispatch_id(), Some(pool_id), true);
        // Parked before the asks are handed to a thread: a refused hand-over drops it, which ends the turn.
        let asker = Some(pool.note_asking(message, who.clone(), ask));
        let mut parked = HostParked { pool, who, turn: Some(turn), hold: Some(hold), for_ask: admitted_for(message), asked, asker };
        let answered = move || {
            parked.pool.procs.with_or_new(&parked.who, |proc| proc.answering.push(ask));
            let answering = HostAnswering { pool: Arc::clone(&parked.pool), process: parked.who.clone(), ask };
            let runs = crate::resumable::ask_runs(requests);
            if let Some(kernel) = kernel.as_deref().filter(|_| runs.iter().any(|run| matches!(run, AskRun::Later(_)))) {
                join_later(kernel, parked, &runs, answering);
                return;
            }
            let replies = contained(|| {
                let (Some(kernel), Some(turn)) = (kernel.as_deref(), parked.turn.as_mut()) else { return Vec::new() };
                let Some(held) = turn.held.as_mut() else { return Vec::new() };
                runs.iter()
                    .flat_map(|run| match run {
                        AskRun::Answered(now) => held.answer_asks(kernel, &turn.continuation, now, ask, pool_id),
                        AskRun::Later(_) => Vec::new(),
                    })
                    .collect()
            });
            drop(answering);
            parked.resume_with(replies);
        };
        // Its asks may wait on a dispatch whose store reads need the I/O pool (G-ORBITAL-CORE-368).
        match on {
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            AnswerOn::IoPool => {
                if let Err(error) = crate::os_host::workers::Workers::waiting().submit(answered) {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %error, "the dispatch lane refused a parked turn's host asks; the turn ends");
                }
            }
            #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
            AnswerOn::IoPool => {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a kernel with no I/O pool parked a turn's host asks on it; the turn ends");
                drop(answered);
            }
            AnswerOn::ThisThread => answered(),
        }
    }

    /// Park `turn`, whose dispatch waits on `requests` the host answers (its flight hands them over), as a turn parked on
    /// the I/O pool's answers is: its process counts it as asking and admits nothing but its rest ([`AskingHold`]). The
    /// host's replies come through [`HostParked::answer`], which puts the turn at the front of its mailbox.
    pub(crate) fn park_for_host(&self, message: &super::Turn<'_>, mut turn: YieldedTurn, frame: Option<String>, holds: bool) -> HostParked {
        let pool = Arc::clone(&self.owners);
        let who = frame.map_or_else(|| message.running_process(), |frame| ProcessId::store_call(&frame));
        // Only an unkeyed ask holds the process; a keyed one leaves it free (EXEC-CONC-1).
        let hold = holds.then(|| {
            pool.procs.with_or_new(&who, |proc| proc.asking += 1);
            AskingHold { pool: Arc::clone(&pool), process: who.clone() }
        });
        turn.origin.join(&message.origin());
        turn.parked_ns = super::scheduler::clock_ns();
        ParkCounts::note(&pool.parks.on_host_asks);
        message.note_rest(turn.continuation.dispatch_id(), true);
        let asked = super::process_drive::Answering::of(super::process_drive::AskId::mint(), turn.continuation.dispatch_id(), Some(pool.id()), true).for_host(turn.held.as_ref().and_then(|held| held.token));
        let asker = Some(pool.note_asking(message, who.clone(), asked.ask()));
        HostParked { pool, who, turn: Some(turn), hold, for_ask: admitted_for(message), asked, asker }
    }

    /// Park `turn`, whose dispatch waits on a store call, until that call's reply lands (P5-4): it keeps the session turn
    /// its drive handed over on this thread, and its rest goes to the front of this kernel's mailbox. A turn with no
    /// reply left to wait on is ready: its rest goes there now, as a yielded one does.
    pub(crate) fn park_turn(&self, message: &super::Turn<'_>, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        turn.session_turn = turn.continuation.held.take().map(|held| *held);
        // A run whose children are all parked waits on all of their replies with one wake (P-058 L7).
        let children = RuntimeKernel::child_waits(&turn.continuation);
        let who = message.running_process();
        if !children.is_empty() {
            let pool = &self.owners;
            let on_owner = children.iter().any(|wait| matches!(wait, ChildWait::Owner(_)));
            ParkCounts::note(if on_owner { &pool.parks.on_owner_calls } else { &pool.parks.on_store_calls });
            pool.log_park(format!("children:{}", children.len()));
            message.note_rest(turn.continuation.dispatch_id(), true);
            pool.park_until(who, turn, admitted_for(message), None, |wake| RuntimeKernel::when_a_child_ready(&children, wake));
            return;
        }
        let call = turn.continuation.parked_on_call().cloned();
        let owner_call = turn.continuation.parked_on_owner_call().cloned();
        let pool = &self.owners;
        match (call, owner_call) {
            (Some(call), _) => {
                ParkCounts::note(&pool.parks.on_store_calls);
                pool.log_park(format!("store:{}", call.key()));
                message.note_rest(turn.continuation.dispatch_id(), true);
                pool.park(who, turn, admitted_for(message), &call);
            }
            (None, Some(slot)) => {
                ParkCounts::note(&pool.parks.on_owner_calls);
                pool.log_park(slot.what().to_string());
                message.note_rest(turn.continuation.dispatch_id(), true);
                pool.park_on_owner_call(who, turn, admitted_for(message), &slot);
            }
            (None, None) => {
                turn.continuation.running = true;
                self.continue_owner_turn(message, turn);
            }
        }
    }

    /// Park `turn`, a message of store ask `frame` that waits on a store call or on a call to another owner (P-058 L5),
    /// until that call's reply lands: its rest goes to the front of the frame's mailbox, which runs nothing else meanwhile.
    /// A pass with no reply left to wait on is ready, as in [`Self::park_turn`].
    pub(crate) fn park_store_call_turn(&self, message: &super::Turn<'_>, frame: &str, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        let pool = &self.owners;
        let children = RuntimeKernel::child_waits(&turn.continuation);
        if !children.is_empty() {
            turn.session_turn = turn.continuation.held.take().map(|held| *held);
            pool.log_park(format!("store-call:{frame}:children:{}", children.len()));
            message.note_store_call_parked();
            pool.park_store_call(frame, turn, |wake| RuntimeKernel::when_a_child_ready(&children, wake));
            return;
        }
        if let Some(call) = turn.continuation.parked_on_call().cloned() {
            turn.session_turn = turn.continuation.held.take().map(|held| *held);
            ParkCounts::note(&pool.parks.on_store_calls);
            pool.log_park(format!("store-call:{frame}:store:{}", call.key()));
            message.note_store_call_parked();
            pool.park_store_call(frame, turn, |wake| call.when_ready(wake));
            return;
        }
        if let Some(slot) = turn.continuation.parked_on_owner_call().cloned() {
            turn.session_turn = turn.continuation.held.take().map(|held| *held);
            ParkCounts::note(&pool.parks.on_owner_calls);
            pool.log_park(format!("store-call:{frame}:{}", slot.what()));
            message.note_store_call_parked();
            pool.park_store_call(frame, turn, |wake| slot.when_ready(wake));
            return;
        }
        turn.session_turn = turn.continuation.held.take().map(|held| *held);
        turn.continuation.running = true;
        self.continue_store_call_turn(message, frame, turn);
    }

    /// The dispatches parked on calls, abandoned ones waiting to end their calls' frames included.
    pub fn parked_call_count(&self) -> usize {
        let pool = &self.owners;
        pool.parked.lock().turns.len()
    }

    /// The latest parks, numbered from the pool's first: `<trait>:<event>` of a call to another owner, `store:<key>` of a
    /// store call.
    pub fn recent_parks(&self) -> Vec<(u64, String)> {
        let pool = &self.owners;
        pool.park_log.lock().1.iter().cloned().collect()
    }

    /// `<trait>:<event>` of the unit each dispatch parked on a call to another owner now waits on, in park order.
    pub fn parked_owner_call_units(&self) -> Vec<String> {
        let parked = self.owners.parked.lock();
        let mut units: Vec<(u64, String)> = parked.turns.iter().filter_map(|held| held.turn.continuation.parked_on_owner_call().map(|slot| (held.id, slot.what().to_string()))).collect();
        units.sort();
        units.into_iter().map(|(_, what)| what).collect()
    }

    /// The dispatches parked on a call to another owner, abandoned ones waiting for the reply included.
    pub(crate) fn parked_owner_call_count(&self) -> usize {
        let pool = &self.owners;
        pool.parked.lock().turns.iter().filter(|held| held.turn.continuation.parked_on_owner_call().is_some()).count()
    }

    /// The dispatches parked on a call to another owner that only the thread landing the call's reply resumes: the wake
    /// is registered on the call and the mailbox it resumes in runs no turn (a running one takes the resume itself).
    pub fn parked_owner_calls_awaiting_reply(&self) -> usize {
        let pool = &self.owners;
        let waiting: Vec<ProcessId> = pool.parked.lock().turns.iter().filter(|held| held.turn.continuation.parked_on_owner_call().is_some_and(|slot| slot.awaits_wake())).map(|held| held.who.clone()).collect();
        waiting.into_iter().filter(|who| !pool.procs.with(who, |proc| proc.queued).unwrap_or(false)).count()
    }

    /// Answer every open owner call and viewer reply with `down`: the program ended.
    pub(super) fn end_owner_and_viewer_calls(&self, down: &super::call::Down) {
        let pool = &self.owners;
        pool.viewer_dispatches.end_open(down);
        pool.calls_open.end_all(down);
    }

    /// Viewers' dispatches sent and not answered, and those still waiting in a mailbox.
    pub(crate) fn viewer_dispatch_counts(&self) -> (usize, usize) {
        let pool = &self.owners;
        let mut queued = 0;
        pool.procs.each(|_, proc| queued += proc.queue.iter().filter(|message| matches!(message, OwnerMessage::Dispatch(_))).count());
        (pool.viewer_dispatches.open(), queued)
    }

    /// The viewer sessions with an owner message waiting (EXEC-CONC-10): such a session is not quiet.
    pub(crate) fn sessions_with_owner_mail(&self) -> std::collections::HashSet<String> {
        self.owners.sessions_with_mail()
    }

    /// Whether a dispatch of `session` waits on a call: that session's completions and ticks wait in its mailbox.
    pub(crate) fn session_waits_on_call(&self, session: &str) -> bool {
        self.owners.session_waits(session)
    }

    /// The sessions waiting on a call, and the dispatches waiting for such a session's turn.
    pub(crate) fn session_call_counts(&self) -> (usize, usize) {
        let mut held = 0;
        self.owners.procs.each(|id, proc| held += usize::from(id.is_session() && proc.held > 0));
        (held, 0)
    }

    /// A dispatch that deferred keys has ended: its owners' postponed completions may run now.
    pub(crate) fn wake_postponed(&self) {
        self.owners.wake();
    }

    /// The owner pool when its mailboxes run on scheduler threads, not on the calling thread.
    pub(super) fn owner_pool_on_threads(&self) -> Option<Arc<OwnerPool>> {
        Some(Arc::clone(self.owner_pool())).filter(|pool| pool.threads())
    }

    pub(crate) fn owner_pool(&self) -> &Arc<OwnerPool> {
        &self.owners
    }

    /// A dispatch of `lineage` (none for work of no delivery) moved `trait_name` into a state its `[background]` ticks
    /// `ticks` wait on: their firings are that chain's work until another dispatch moves the trait into one again.
    pub(super) fn note_ticks_armed(&self, trait_name: &str, ticks: &[String], lineage: Option<&Arc<super::mount_barrier::MountLineage>>) {
        let mut book = self.owner_pool().due_ticks.book.lock();
        for tick in ticks {
            let key = (trait_name.to_string(), tick.clone());
            match lineage {
                Some(lineage) => book.armed.insert(key, Arc::downgrade(lineage)),
                None => book.armed.remove(&key),
            };
        }
    }

    /// Whether `trait_name`'s rows are owners a scheduler runs: a keyed trait mounted on a server endpoint (`boot`,
    /// `http`, `stdio`), so one instance per row for the program's life.
    fn scheduled_rows(&self, trait_name: &str) -> bool {
        self.program().listeners.is_keyed(trait_name) && self.program().server_endpoint_traits.contains(trait_name)
    }


    /// The refusal of a nested dispatch's unit on `owner`'s state, stepped from `from`; `inside` when the thread runs a
    /// step on the callee's kernel under an outer dispatch.
    fn refused_nested(trait_name: &str, row: Option<&str>, owner: &ProcessId, from: Option<usize>, inside: bool) -> KernelError {
        let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: owner.spelled(), from: owner_label(from) };
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, inside, "owner:nested-crossing-refused");
        KernelError::NestedCrossing(edge)
    }

    /// The program's mailbox, when a parked turn holds it now (P-058 L1).
    pub(crate) fn owner_hold_count(&self) -> usize {
        usize::from(self.owners.program_held())
    }

    /// The row processes parked turns hold now (P-058 L6).
    pub(crate) fn row_hold_count(&self) -> usize {
        let pool = &self.owners;
        let mut held = 0;
        pool.procs.each(|id, proc| held += usize::from(matches!(id, ProcessId::Row(..)) && proc.held > 0));
        held
    }

    /// The park and resume running totals for this program.
    pub(crate) fn park_tables(&self) -> Vec<(&'static str, usize)> {
        let pool = &self.owners;
        let mut rows = pool.parks.tables();
        rows.extend(pool.viewer_dispatches.times.tables());
        rows
    }

    /// The calls sent to row kernels and not yet answered, and the callers waiting on one.
    pub(crate) fn owner_call_counts(&self) -> (usize, usize) {
        let calls = self.owners.calls.lock();
        (calls.open, calls.waiting)
    }

    /// The scheduler `viewer`'s dispatches run on.
    pub(crate) fn viewer_owner(&self, viewer: &str) -> Option<ProcessId> {
        Some(ProcessId::viewer(viewer))
    }

    /// Start this program's owner pool now rather than at its first dispatch, when a host serves its owners; answers
    /// whether one serves them.
    pub fn start_owners(&self) -> bool {
        true
    }

    /// Every process of this kernel's pool with a mailbox: its id, the mail waiting, whether a turn of it is parked on a
    /// call and whether one waits on a host ask.
    pub(crate) fn mailboxes(&self) -> Vec<(ProcessId, usize, bool, bool, u64, u8)> {
        let mut out = Vec::new();
        self.owner_pool().procs.each(|id, proc| {
            let mail = !proc.queue.is_empty() || !proc.opener_mail.is_empty();
            let arrival = if mail { proc.seq } else { 0 };
            let rank = if mail { proc.rank.load(std::sync::atomic::Ordering::Acquire) } else { RANK_LAST };
            out.push((id.clone(), proc.queue.len() + proc.opener_mail.len(), proc.held > 0, proc.asking > 0, arrival, rank));
        });
        out
    }

    /// Posted mail in this kernel's pool waits for its opener to take it.
    pub fn hold_mail_for_opener(&self) {
        self.owner_pool().held_for_opener.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether posted mail in this kernel's pool waits for its opener to take it.
    pub fn holds_mail_for_opener(&self) -> bool {
        self.owner_pool().held_for_opener.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The kernel that owns `site`'s row: a scheduler for a program-wide row once a pool serves the program, else this one.
    pub(crate) fn owner_of_site(&self, trait_name: &str, row: &str) -> ProcessId {
        if row == crate::process_result::RUNTIME_SINGLETON || !self.scheduled_rows(trait_name) {
            return ProcessId::Program;
        }
        self.owner_pool().row_id(trait_name, row)
    }
}

impl crate::kernel::Turn<'_> {
    /// Hand the rows of a tick this kernel does not own to their schedulers; answers the rows it keeps. A viewer's rows
    /// go to that viewer's scheduler, which steps them in its session.
    pub(super) fn send_tick_rows(&self, trait_name: &str, tick: &str, session: Option<Arc<str>>, rows: Vec<(String, String)>, due: bool) -> Vec<(String, String)> {
        if let Some(session) = session {
            let pool = self.kernel().owner_pool();
            let owner = pool.session_scheduler(&session);
            if Some(owner) == self.owner_index() {
                return rows;
            }
            pool.mail_tick(ProcessId::viewer(&session), OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), rows, due, context: self.envelope_in(Some(session)) });
            return Vec::new();
        }
        if !self.kernel().scheduled_rows(trait_name) {
            return rows;
        }
        let pool = self.kernel().owner_pool();
        let mut kept = Vec::new();
        let mut sent: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
        for (state_entity, row) in rows {
            let owner = pool.scheduler_of(trait_name, &row);
            if Some(owner) == self.owner_index() {
                kept.push((state_entity, row));
            } else {
                sent.entry(owner).or_default().push((state_entity, row));
            }
        }
        for rows in sent.into_values() {
            for row in rows {
                let process = pool.row_id(trait_name, &row.1);
                pool.mail_tick(process, OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), rows: vec![row], due, context: self.envelope_in(None) });
            }
        }
        kept
    }

    /// A host-driven run (a raw `start_dispatch`) takes its process's hold when it starts and keeps it, in its
    /// continuation, until the run ends or is dropped: a second raw start into the process is refused busy, and its
    /// mailbox runs nothing else meanwhile (EXEC-CONC-1, a process runs one message at a time). A mailbox turn and a nested
    /// run take none.
    pub(crate) fn hold_host_run(&self, trait_name: &str, entity_id: Option<&str>) -> Result<Option<SessionCallTurn>, KernelError> {
        if self.mailbox().is_some_and(|mailbox| !mailbox.kind.is_host_run()) || self.inside_unit() || self.nested_here() {
            return Ok(None);
        }
        let pool = self.kernel().owner_pool();
        let ask = super::process_drive::AskId::mint();
        let process = match self.owner_index() {
            None => ProcessId::Program,
            Some(index) if index < pool.sessions => match self.thread_session().or_else(|| self.thread_asker()) {
                Some(session) => ProcessId::Session(session),
                None => return Ok(None),
            },
            Some(_) => match entity_id {
                Some(row) => pool.row_id(trait_name, row),
                None => return Ok(None),
            },
        };
        let busy = pool.procs.with_or_new(&process, |proc| {
            if proc.held > 0 {
                return Some((proc.answering.clone(), proc.queue.len()));
            }
            proc.hold_up();
            proc.answering.push(ask);
            None
        });
        if let Some((answering, queued)) = busy {
            #[cfg(feature = "std")]
            let origin = std::backtrace::Backtrace::force_capture().to_string();
            #[cfg(not(feature = "std"))]
            let origin = "";
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?process, trait_name, answering = ?answering, queued, origin = %origin, "owner:host-run-refused-busy");
            return Err(KernelError::ProcessBusy { process: format!("{process:?}") });
        }
        let on_queue = pool.runner().and_then(|runner| runner.here_queue().map(|queue| queue.held()));
        Ok(Some(SessionCallTurn { pool: Arc::clone(pool), process, instance: None, holder: Some((ask, on_queue)) }))
    }

    /// The rest of a dispatch dropped while parked (its session ended): its waiter is answered with the error now, and the
    /// frame of each store call it had open ends once that call has its reply, as the dispatch would have ended it; a
    /// call whose driver ran nested in the dispatch ends with it.
    pub(crate) fn end_abandoned(&self, mut turn: YieldedTurn) {
        drop(turn.held.take());
        drop(turn.session_turn.take());
        turn.abandoned = true;
        let mut waiting = None;
        for (call, in_place) in turn.continuation.open_store_calls() {
            if in_place && !call.ready() {
                self.kernel().store_calls.land(call.key(), &crate::resumable::DispatchOutcomes::default());
            }
            if call.ready() {
                self.end_store_call(call.key());
            } else if waiting.is_none() {
                waiting = Some(call);
            }
        }
        match waiting {
            Some(call) => self.kernel().owners.park(self.running_process(), turn, admitted_for(self), &call),
            None => drop(turn),
        }
    }

    /// A viewer's dispatch begun off the scheduler threads (P-058 P5-3, owner 2026-11-30 night, R1): sent to the mailbox
    /// of the session kernel the viewer's dispatches run on, and run there by a scheduler thread in the viewer's session,
    /// asker and detachment and in the host's per-thread state; the caller waits on the reply, from inside another
    /// process's turn too (a message to the callee's process). Answered back, refused, for a thread
    /// with no viewer, and where nothing could answer it while the thread waits: inside a store call's work or a store
    /// driver's run, or a thread running a step on the viewer's own kernel or holding that process's turn.
    pub fn send_viewer_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        self.send_viewer_dispatch_in(dispatch)
    }

    fn send_viewer_dispatch_in(&self, mut dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        let (session, asker) = (self.thread_session(), self.thread_asker());
        dispatch.for_ask = self.answers_a_parked_ask().or_else(|| session.clone().or_else(|| asker.clone()).and_then(|viewer| self.answering_for(&self.kernel().owners, &ProcessId::viewer(&viewer))));
        dispatch.asked_by_host = dispatch.asked_by_host.or_else(|| self.parked_asker_host());
        if let Some(viewer) = session.clone().or_else(|| asker.clone()).filter(|_| dispatch.for_ask.is_none()) {
            if let Some(refused) = self.refuse_wait_on_answering(&self.kernel().owners, &ProcessId::viewer(&viewer)) {
                return Ok(refused);
            }
        }
        let Some(viewer) = session.clone().or_else(|| asker.clone()) else { return Err(dispatch) };
        let pool = self.kernel().owner_pool();
        let to = ProcessId::viewer(&viewer);
        if self.waits_on_itself(&to) {
            return Err(dispatch);
        }
        let thread = super::viewer_dispatch::ViewerThread::of_turn(self);
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, viewer = %viewer, to = %to.spelled(), "owner:viewer-dispatch");
        let how = self.deposit_for(pool, &to);
        dispatch.origin.join(&self.origin());
        Ok(pool.send_dispatch(&super::viewer_dispatch::Resend { to, viewer: viewer.to_string(), thread }, dispatch, how))
    }

    /// A dispatch a host's thread begins on the program's own state with no viewer (P-058 L8): an inbound delivery, a
    /// program-session dispatch, a mount the host runs for itself. Sent to the program's mailbox and run there by a
    /// scheduler thread in the program session and the host's per-thread state, so its crossings into keyed rows are
    /// calls that park; the caller waits on the reply. Program dispatches start in the order they arrive in the mailbox,
    /// one at a time: the next waits while one runs or is parked. Answered back to run where it is where
    /// [`Self::send_viewer_dispatch`] answers back, and for a thread with a viewer, whose dispatch is that one's.
    pub fn send_program_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        self.send_program_dispatch_in(dispatch)
    }

    fn send_program_dispatch_in(&self, mut dispatch: super::viewer_dispatch::ViewerDispatch) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        if self.thread_session().is_some() || self.thread_asker().is_some() {
            return Err(dispatch);
        }
        let pool = self.kernel().owner_pool();
        if pool.inside_unit_of_a_scheduler(self) {
            return Err(dispatch);
        }
        let thread = super::viewer_dispatch::ViewerThread::of_turn(self);
        // A dispatch addressed to a keyed row is that row's (P-058 L8b): its owner's message, ordered per instance, never
        // the program's.
        let row = dispatch.target.take().filter(|(trait_name, row)| row != crate::process_result::RUNTIME_SINGLETON && self.kernel().scheduled_rows(trait_name));
        let (to, viewer) = match &row {
            Some((trait_name, row)) => (pool.row_id(trait_name, row), format!("row {trait_name}#{row}")),
            None => (ProcessId::Program, PROGRAM_DISPATCHES.to_string()),
        };
        if self.waits_on_itself(&to) {
            dispatch.target = row;
            return Err(dispatch);
        }
        // The continuation of a sessionless dispatch is the program's, so a program ask admits a row leg's too.
        dispatch.for_ask = self.answers_a_parked_ask().or_else(|| self.answering_for(pool, &to)).or_else(|| self.answering_for(pool, &ProcessId::Program));
        dispatch.asked_by_host = dispatch.asked_by_host.or_else(|| self.parked_asker_host());
        if row.is_none() && dispatch.for_ask.is_none() {
            if let Some(refused) = self.refuse_wait_on_answering(pool, &ProcessId::Program) {
                return Ok(refused);
            }
        }
        dispatch.target = row;
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, to = %to.spelled(), "owner:program-dispatch");
        let how = self.deposit_for(pool, &to);
        dispatch.origin.join(&self.origin());
        Ok(pool.send_dispatch(&super::viewer_dispatch::Resend { to, viewer, thread }, dispatch, how))
    }

    /// A dispatch or mount a guest's host begins on this, the guest's, program (P-058): sent as
    /// [`Self::send_viewer_dispatch`] sends it, else as [`Self::send_program_dispatch`], judged by this program's owners
    /// alone. A thread running another program's owner's turn (the guest's opener's) sends it and waits. A guest that `calls_back` into its opener (opened with `program: true`) from an opener's turn that
    /// is running, not parked on a host ask, is refused: the opener's turn would wait holding the process the guest's
    /// call back needs, and a synchronous frame cannot park.
    pub fn send_guest_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch, calls_back: bool) -> Result<super::viewer_dispatch::ViewerReply, super::viewer_dispatch::ViewerDispatch> {
        if self.guest_opener_turn(calls_back).is_none() {
            return Err(dispatch);
        }
        self.send_viewer_dispatch_in(dispatch).or_else(|dispatch| self.send_program_dispatch_in(dispatch))
    }

    /// The one door a host begins a dispatch through (P-058 step 11 W9): sent to its owner as `to` names, from a turn of
    /// another process too, and the host only waits on the reply. A dispatch nothing could answer while its poster
    /// waits (the poster's own turn holds the process it is for, EXEC-CONC-1) is answered with that refusal, never run
    /// in place.
    pub fn post_dispatch(&self, dispatch: super::viewer_dispatch::ViewerDispatch, to: super::viewer_dispatch::PostTo) -> super::viewer_dispatch::ViewerReply {
        use super::viewer_dispatch::{PostTo, ViewerReply};
        let sent = match to {
            PostTo::Viewer => self.send_viewer_dispatch(dispatch).or_else(|dispatch| self.send_program_dispatch(dispatch)),
            PostTo::Program => self.send_program_dispatch(dispatch),
            PostTo::Guest { calls_back } => self.send_guest_dispatch(dispatch, calls_back),
        };
        sent.unwrap_or_else(|dispatch| {
            drop(dispatch);
            ViewerReply::answered(Err(Self::refused_post().into()))
        })
    }

    /// Send the due `tick` of `trait_name` that this turn's ask waits on; `None` when it was coalesced, refused or given up.
    pub(crate) fn post_asked_tick(&self, trait_name: &str, tick: &str, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        let for_ask = self.answers_a_parked_ask().or_else(|| self.answering_for(self.kernel().owner_pool(), &ProcessId::Program));
        if let Some(answering) = self.answered() {
            if !self.kernel().owner_pool().await_tick(answering.ask(), &(trait_name.to_string(), tick.to_string())) {
                return (DueTickSent::SelfWait, None);
            }
        }
        let mut origin = self.origin();
        if let Some(asker) = for_ask.and_then(|ask| self.kernel().owner_pool().asker_origin(ask)) {
            origin.join(&asker);
        }
        self.kernel().post_waited_tick(trait_name, tick, WaitedTick { lineage, for_ask, asked_by_host: self.parked_asker_host(), report: true, origin })
    }

    /// The refusal of a dispatch posted from a thread that waits on itself (EXEC-CONC-14).
    pub(super) fn refused_post() -> KernelError {
        KernelError::SelfWait("a dispatch was posted from a turn that holds the process it is for, or from a store call, or by a viewer's thread to the program, or by a guest's opener into a guest that calls back: nothing could answer it while its poster waits, and a synchronous frame cannot park (EXEC-CONC-14)".to_string())
    }

    /// Where this turn's post to `to` goes: a queued start's post to its own process is the rest of the message in hand.
    fn deposit_for(&self, pool: &OwnerPool, to: &ProcessId) -> Deposit {
        match self.mailbox() {
            Some(mailbox) if mailbox.kind == MessageKind::QueuedStart && mailbox.pool == pool.id() && &mailbox.process == to => Deposit::Front,
            _ => Deposit::Bounded,
        }
    }

    /// Whether a dispatch for process `to` posted from this thread could never be answered while the thread waits for it:
    /// the thread works on the store seam, runs a step at `to`'s place, or runs `to`'s own message.
    fn waits_on_itself(&self, to: &ProcessId) -> bool {
        let pool = self.kernel().owner_pool();
        // A unit on the seam this thread is running now (a store driver's run): not the seam a deferred asker's context
        // names, which is its identity (EXEC-IDENTITY-1).
        (self.on_seam() && self.inside_unit())
            || pool.inside_unit_of(self, pool.place_of(to))
            // A host-run message is a host's raw start that waited in the mailbox: what it posts is sent behind it, as a raw
            // start's is (EXEC-CONC-2).
            || self.mailbox().is_some_and(|mailbox| !mailbox.kind.is_host_run() && mailbox.pool == pool.id() && &mailbox.process == to)
    }

    /// The host answer this turn runs under, when it answers an ask `process` waits on: a parked turn's, or a raw run's its
    /// host holds here.
    fn answering_for(&self, pool: &Arc<OwnerPool>, process: &ProcessId) -> Option<super::process_drive::AskId> {
        let ask = self.answered()?.ask();
        pool.procs.with(process, |proc| proc.answering.contains(&ask)).unwrap_or(false).then_some(ask)
    }

    /// The host answer this turn runs under, when it answers an ask of a turn parked on this pool (P-058 W19b): what it
    /// posts is sent, never run here, and the asking process admits it beside the parked turn.
    fn answers_a_parked_ask(&self) -> Option<super::process_drive::AskId> {
        self.answered().filter(|answering| answering.parked() && answering.pool() == Some(self.kernel().owners.id())).map(super::process_drive::Answering::ask)
    }

    /// The host flight of the parked turn whose ask this turn answers.
    fn parked_asker_host(&self) -> Option<u64> {
        self.answered().filter(|answering| answering.parked() && answering.pool() == Some(self.kernel().owners.id())).and_then(super::process_drive::Answering::host)
    }

    /// Whether this turn is the message of a completion: the route of a host's answer.
    pub(crate) fn on_completion_turn(&self) -> bool {
        self.mailbox().is_some_and(|mailbox| mailbox.kind == MessageKind::Completion)
    }

    /// Whether the message this turn runs on kernel `on` is for no row of that kernel, or for `trait_name`'s row `row`.
    fn runs_row(&self, pool: &OwnerPool, on: Option<usize>, trait_name: &str, row: &str) -> bool {
        match self.mailbox().filter(|mailbox| mailbox.pool == pool.id() && mailbox.to == on).map(|mailbox| &mailbox.process) {
            Some(ProcessId::Row(own_owner, own_row)) => *own_owner == pool.row_owner(trait_name) && **own_row == *row,
            _ => true,
        }
    }

    /// Whether this turn runs another program's owner's turn, or answers an ask of one parked: `None` for a guest that
    /// calls back from an opener's turn that is running, which would wait holding the process the guest's call back needs.
    /// A turn parked on a host ask holds nothing the guest's call back needs.
    fn guest_opener_turn(&self, calls_back: bool) -> Option<bool> {
        let me = self.kernel().owners.id();
        let answering = self.answered().filter(|answering| answering.pool().is_some_and(|pool| pool != me));
        let in_opener = answering.is_some() || self.mailbox().is_some_and(|mailbox| mailbox.pool != me);
        let running = in_opener && !answering.is_some_and(|answering| answering.parked());
        if running && calls_back {
            return None;
        }
        Some(in_opener)
    }

    /// Whether someone waits on the cascade this thread runs, so a delivery to another owner in it steps here under that
    /// owner's turn instead of being sent: everything but detached work (an owner's message, a completion no viewer and
    /// no awaiting dispatch asked for), whose cascade nobody reads.
    pub(super) fn viewer_waits(&self) -> bool {
        !self.thread_detached()
    }

    /// Where a delivery to `trait_name` on `row` steps (EXEC-CONC-11, EXEC-CONC-14): sent to another process when nobody waits on this
    /// cascade, called there from a unit a viewer waits on, refused from a dispatch nested in place or a caller that runs
    /// a step on the callee's kernel and does not park, else here, in the process that owns the state. A crossing between processes is
    /// a message, never a step of another process's state in place.
    #[cfg(test)]
    pub(super) fn unit_owner(&self, trait_name: &str, row: Option<&str>) -> Result<UnitOwner, KernelError> {
        self.unit_owner_in(trait_name, row, false, self.thread_session().as_deref())
    }

    /// Where a unit's delivery steps, for a unit of a drive that parks on a call it makes (`parks`): a call parks its caller,
    /// so the callee may need the thread the caller holds. `in_session`: the unit steps in a viewer's session, as its run's
    /// context fixed it.
    pub(super) fn unit_owner_in(&self, trait_name: &str, row: Option<&str>, parks: bool, session: Option<&str>) -> Result<UnitOwner, KernelError> {
        let pool = self.kernel().owner_pool();
        // A store ask's frame steps wherever its work runs (EXEC-STORE-4): its mailbox's worker, or the thread holding it.
        if row.is_some_and(|row| self.kernel().is_store_call_row(row)) {
            return Ok(UnitOwner::Here);
        }
        // A store call's work reaches every other owner by a call, the Program included (G-ORBITAL-CORE-339).
        let store_call_work = self.mailbox().is_some_and(|mailbox| mailbox.process.is_store_call());
        let here = if store_call_work { None } else { self.owner_index() };
        let owner = self.owner_of(pool, trait_name, row, session);
        let row_name = row.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        if store_call_work {
            return self.crossing(pool, trait_name, row, owner, parks, true);
        }
        if pool.place_of(&owner) != here {
            return self.crossing(pool, trait_name, row, owner, parks, false);
        }
        // A row is a process of its own (P-058 L6): its message's other rows, siblings on the same kernel, are other
        // processes, reached by a message.
        if row.is_some_and(|row| row != crate::process_result::RUNTIME_SINGLETON) && self.kernel().scheduled_rows(trait_name) && !self.runs_row(pool, self.owner_index(), trait_name, row_name) {
            return self.crossing(pool, trait_name, row, owner, parks, false);
        }
        Ok(UnitOwner::Here)
    }

    /// A unit on another process's state: sent when nobody waits on this cascade, else called. A dispatch nested in place
    /// holds its outer dispatch's turn and may not call; a caller that runs a step on the callee's kernel and does not park
    /// would wait on itself: each is refused, naming the edge (owner 2026-12-01).
    fn crossing(&self, pool: &Arc<OwnerPool>, trait_name: &str, row: Option<&str>, owner: ProcessId, parks: bool, store_call_work: bool) -> Result<UnitOwner, KernelError> {
        if !store_call_work && !self.viewer_waits() {
            return Ok(UnitOwner::Send(Arc::clone(pool), owner));
        }
        // Work that reaches the instance a called unit parked on the store call it serves holds would wait on its own
        // waiter, or step the state that unit replays (P-058 L2, cycle 4): refused, naming the store edge.
        if let Some(frame) = pool.instance_waits_on_this_store_call(&self.origin(), &owner, trait_name, row.unwrap_or(crate::process_result::RUNTIME_SINGLETON)) {
            let from = if store_call_work { format!("store ask {frame}'s frame") } else { format!("work serving store ask {frame}") };
            let edge = NestedCrossing { trait_name: trait_name.to_string(), row: row.map(str::to_string), to: format!("{} (a unit parked on store ask {frame} holds it)", owner.spelled()), from };
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, edge = %edge, "owner:nested-crossing-refused");
            return Err(KernelError::NestedCrossing(edge));
        }
        if self.nested_here() {
            return Err(RuntimeKernel::refused_nested(trait_name, row, &owner, self.owner_index(), false));
        }
        if pool.inside_unit_of(self, pool.place_of(&owner)) && !parks {
            return Err(RuntimeKernel::refused_nested(trait_name, row, &owner, self.owner_index(), true));
        }
        Ok(UnitOwner::Call(Arc::clone(pool), owner))
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod posted_dispatch_tests {
    use super::*;
    use orbital_core_base::effect_types::RuntimeEnvironment;

    // Control: a host's thread running nothing in place is no opener's turn.
    #[test]
    fn control_a_thread_running_nothing_in_place_is_no_openers_turn() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let turn = kernel.program_turn();
        assert_eq!((turn.guest_opener_turn(false), turn.guest_opener_turn(true)), (Some(false), Some(false)));
    }

    /// `Page` seeds on `/desk`; `Seeder` hears the route's `$MOUNT`.
    fn mounting_desk() -> Arc<RuntimeKernel> {
        mounting_desk_on(false)
    }

    fn mounting_desk_on(calling_thread: bool) -> Arc<RuntimeKernel> {
        super::store_call_tests::served_on(calling_thread, serde_json::json!({ "name": "desk", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "string", "default": "" }] },
            "traits": [
                { "name": "Page", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } },
                { "name": "Seeder", "linkedEntity": "Note", "listens": [{ "event": "$MOUNT", "triggers": "SEED_PAGE" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "SEED_PAGE", "name": "Seed page", "payloadSchema": [{ "name": "route", "type": "string", "required": true }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": [["set", "@entity.got", "@payload.route"]] }] } }],
            "pages": [{ "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Page" }] }] }] }))
    }

    fn desk_mount(route: Option<&str>) -> super::super::viewer_dispatch::RouteMount {
        let seed = crate::effects::MountSeed { r#trait: "Page".to_string(), event: crate::effects::LifecycleEvent::Init };
        super::super::viewer_dispatch::RouteMount { route: route.map(str::to_string), crumb: None, seeds: vec![seed], entity_id: None, payload: Value::Null, locale: None }
    }

    // P-058 step 11 W9: a route mount is posted once and is the kernel's to sequence: its `$MOUNT` deliveries are sent to
    // the program's mailbox, the seeds follow as the next message once their lineage settles, and the one reply carries
    // the deliveries' outcomes then the seeds'.
    #[test]
    fn a_posted_route_mount_is_sent_and_its_one_reply_answers_the_mount_deliveries_then_the_seeds() {
        let kernel = mounting_desk();
        let reply = kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program);
        assert!(reply.resend.is_some(), "the mount was sent to an owner, not run on the host's thread");
        let outcomes = reply.wait().expect("the mount runs");
        let traits: Vec<&str> = outcomes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!((traits.first(), traits.last()), (Some(&"Seeder"), Some(&"Page")), "{traits:?}");
    }

    // Twin on the calling-thread scheduler: the same mount answers the deliveries then the seeds.
    #[test]
    fn a_posted_route_mount_on_the_calling_thread_answers_the_mount_deliveries_then_the_seeds() {
        let kernel = mounting_desk_on(true);
        let outcomes = kernel.post_route_mount(&kernel.program_turn(), desk_mount(Some("/desk")), None, None, super::super::viewer_dispatch::PostTo::Program).wait().expect("the mount runs");
        let traits: Vec<&str> = outcomes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!((traits.first(), traits.last()), (Some(&"Seeder"), Some(&"Page")), "{traits:?}");
    }

    // Control: a mount whose route announces nothing is one dispatch, still sent, with only the seeds' outcomes.
    #[test]
    fn control_a_route_less_posted_mount_answers_only_its_seeds() {
        let kernel = mounting_desk();
        let reply = kernel.post_route_mount(&kernel.program_turn(), desk_mount(None), None, None, super::super::viewer_dispatch::PostTo::Program);
        assert!(reply.resend.is_some());
        let outcomes = reply.wait().expect("the mount runs");
        assert!(outcomes.iter().all(|(name, _)| name == "Page"), "{outcomes:?}");
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod store_call_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use std::sync::atomic::Ordering;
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
        served_on(false, program)
    }

    /// A served kernel whose owners' mailboxes run on the scheduler threads, or, `calling_thread`, on the calling thread.
    pub(super) fn served_on(calling_thread: bool, program: serde_json::Value) -> Arc<RuntimeKernel> {
        let schema = from_json_value(&program).unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            native,
            Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
        );
        let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
        handles.completions.set_sink(sink.clone());
        std::mem::forget(sink);
        std::mem::forget(handles);
        kernel
    }

    #[test]
    fn a_detached_delivery_to_a_store_asks_own_frame_steps_on_the_kernel_running_the_ask() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        let turn = kernel.message_turn(owner).detached();
        kernel.open_store_call_for_test("store-9");
        assert!(matches!(turn.unit_owner("Driver", Some("store-9")).unwrap(), UnitOwner::Here));
    }

    #[test]
    fn control_a_detached_delivery_to_the_drivers_program_frame_is_sent_to_its_owner() {
        let kernel = served();
        let owner = kernel.viewer_owner("viewer").expect("a served program has schedulers");
        let turn = kernel.message_turn(owner).detached();
        kernel.open_store_call_for_test("store-9");
        assert!(matches!(turn.unit_owner("Driver", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Send(..)));
    }

    // EXEC-CONC-13 (step 4c): a viewer's unit on a keyed row, stepped in its session kernel's outermost turn, is a call
    // to the row's kernel.
    #[test]
    fn a_viewers_unit_on_a_keyed_row_is_a_call_to_the_rows_kernel() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner);
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
    }

    // A called unit runs detached: its own crossing to another owner is sent, never called, so a callee never waits
    // on a caller.
    #[test]
    fn a_called_units_own_crossing_is_sent_never_called() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner).detached();
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Send(..)));
        let place = kernel.place_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, place);
        let row_turn = kernel.message_turn(kernel.owner_of_site("Line", "k1")).detached();
        let _row_unit = stepping(&row_turn);
        assert!(matches!(row_turn.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Send(..)));
    }

    /// `turn` answering a host ask of a mailbox message of `kernel`'s pool: a raw start it makes holds that turn.
    fn answering_its_holders_ask<'k>(kernel: &RuntimeKernel, turn: crate::kernel::Turn<'k>) -> crate::kernel::Turn<'k> {
        turn.answering(&crate::kernel::Answering::of(crate::kernel::AskId::mint(), 1, Some(kernel.owner_pool().id()), false))
    }

    // Owner 2026-11-30 night, Q2 (step 4e, replacing `a_dispatch_nested_in_place_steps_the_row_here`): a raw start that
    // answers its holder's host ask and would have to call another owner fails, naming the edge.
    #[test]
    fn a_dispatch_nested_in_place_that_must_call_another_owner_is_refused_naming_the_edge() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = answering_its_holders_ask(&kernel, kernel.message_turn(owner));
        let _unit = stepping(&turn);
        let refused = match turn.unit_owner("Line", Some("k1")) {
            Err(KernelError::NestedCrossing(edge)) => {
                assert_eq!((edge.trait_name.as_str(), edge.row.as_deref()), ("Line", Some("k1")));
                edge.to_string()
            }
            Err(other) => panic!("refused with another error: {other}"),
            Ok(_) => panic!("a nested dispatch reached another owner's row"),
        };
        assert!(refused.contains("nested in place") && refused.contains("Line") && refused.contains("k1") && refused.contains("scheduler-"), "{refused}");
        assert!(matches!(turn.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)), Err(KernelError::NestedCrossing(edge)) if edge.to == "program"));
    }

    // Control: the same nested dispatch steps its own state (a store call it runs), while a child run inside it
    // is that nested dispatch's own work (owner 2026-12-01).
    #[test]
    fn control_a_nested_dispatch_steps_its_own_state() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = answering_its_holders_ask(&kernel, kernel.message_turn(owner));
        let _unit = stepping(&turn);
        let store_call = "store-own";
        kernel.open_store_call_for_test(store_call);
        assert!(matches!(turn.unit_owner("Desk", Some(store_call)).unwrap(), UnitOwner::Here));
        assert!(matches!(turn.unit_owner("Line", Some("k1")), Err(KernelError::NestedCrossing(edge)) if edge.trait_name == "Line" && edge.row.as_deref() == Some("k1")));
    }

    // Step 4d: a viewer's unit on the program's own state (a `boot` singleton) is a call to the program's kernel.
    #[test]
    fn a_viewers_unit_on_a_program_singleton_is_a_call_to_the_programs_kernel() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner);
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, ProcessId::Program)));
    }

    // A store call's messages step on a row kernel, never a session kernel or the program's, and one key always
    // steps on one kernel.
    #[test]
    fn a_store_call_steps_on_the_row_kernel_its_key_chose() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        for frame in (0..64).map(|n| format!("store-{n}")) {
            let on = pool.store_call_scheduler(&frame);
            assert!(on >= pool.sessions && on < pool.place_ids.len(), "frame {frame} steps on scheduler place {on}");
            assert_eq!(kernel.place_of_store_call(&frame), Some(on));
            assert_eq!(pool.store_call_scheduler(&frame), on);
        }
    }

    fn tick_message() -> OwnerMessage {
        OwnerMessage::Tick { trait_name: "Line".to_string(), tick: "t".to_string(), rows: Vec::new(), due: false, context: Arc::default() }
    }

    fn line(row: &str) -> ProcessId {
        ProcessId::row("Line", row)
    }

    /// Fill `id`'s mailbox to its bound with messages nothing runs; [`empty_mailbox`] gives it back.
    fn fill_mailbox(pool: &OwnerPool, id: &ProcessId) {
        pool.procs.with_or_new(id, |proc| {
            proc.queued = true;
            proc.queue.extend((0..MAILBOX_BOUND).map(|_| tick_message()));
        });
    }

    fn empty_mailbox(pool: &OwnerPool, id: &ProcessId) {
        pool.procs.with(id, |proc| {
            proc.queue.clear();
            proc.queued = false;
        });
        pool.procs.retire(id);
    }

    fn queue_len(pool: &OwnerPool, id: &ProcessId) -> usize {
        pool.procs.with(id, |proc| proc.queue.len()).unwrap_or(0)
    }

    fn idle_holding(pool: &OwnerPool, id: &ProcessId, messages: usize) -> bool {
        pool.procs.with(id, |proc| !proc.queued && proc.queue.len() == messages).unwrap_or(messages == 0)
    }

    fn shared_rows() -> Arc<RuntimeKernel> {
        let listener = |name: &str, entity: &str| json!({ "name": name, "linkedEntity": entity,
            "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "WORK" }] } });
        served_with(json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Doc", "shared": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
            "traits": [
                { "name": "Desk", "linkedEntity": "Doc",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                listener("A", "Doc"), listener("B", "Doc"), listener("C", "Note"), listener("D", "Note")],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "A" }, { "ref": "B" }, { "ref": "C" }, { "ref": "D" }] }] }] }))
    }

    fn bare_shared() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default())
    }

    #[test]
    fn a_host_entry_on_a_shared_kernel_is_a_program_mailbox_message() {
        let kernel = bare_shared();
        assert!(kernel.program_turn().here_program().is_some(), "a shared kernel is served from the start");
        assert!(kernel.program_turn().admit_entry().is_ok(), "a host entry holds no running unit");
    }

    // A dispatch posted from a turn that holds the process it is for is refused (nothing could answer it while its poster
    // waits); one for another process is a message.
    #[test]
    fn a_dispatch_posted_from_the_turn_that_holds_its_process_is_refused_and_one_for_another_is_sent() {
        let kernel = bare_shared();
        let turn = kernel.message_turn(ProcessId::Program);
        assert!(turn.waits_on_itself(&ProcessId::Program), "the program's own turn waits on itself");
        assert!(!turn.waits_on_itself(&ProcessId::viewer("viewer")), "another process answers it");
        assert!(!kernel.program_turn().waits_on_itself(&ProcessId::Program), "control: a turn no message made waits on nobody");
    }

    fn tick_at(trait_name: &str, row: &str) -> OwnerMessage {
        OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: "t".to_string(), rows: vec![(row.to_string(), row.to_string())], due: false, context: Arc::default() }
    }

    #[test]
    fn two_traits_on_one_shared_row_are_one_mailbox_in_arrival_order() {
        let kernel = shared_rows();
        let pool = kernel.owner_pool();
        let (first, second) = (tick_at("A", "r1"), tick_at("B", "r1"));
        let to = Some(pool.scheduler_of("A", "r1"));
        assert_eq!(to, Some(pool.scheduler_of("B", "r1")), "the one process is placed twice");
        let (id, other) = (pool.process_of(to, &first), pool.process_of(to, &second));
        assert_eq!(id, other);
        assert_eq!(id, ProcessId::row("Doc", "r1"), "the mailbox id is the record key");
        {
            pool.procs.with_or_new(&id, |proc| {
                proc.queued = true;
                proc.queue.push_back(first);
                proc.queue.push_back(second);
            });
        }
        let order: Vec<String> = pool.procs.with(&id, |proc| proc.queue.iter().map(|message| match message {
            OwnerMessage::Tick { trait_name, .. } => trait_name.clone(),
            _ => String::new(),
        }).collect()).expect("the mailbox");
        assert_eq!(order, ["A", "B"]);
        empty_mailbox(pool, &id);
    }

    #[test]
    fn control_two_traits_on_a_plain_entity_row_are_two_mailboxes() {
        let kernel = shared_rows();
        let pool = kernel.owner_pool();
        let to = Some(pool.scheduler_of("C", "r1"));
        assert_ne!(pool.process_of(to, &tick_at("C", "r1")), pool.process_of(to, &tick_at("D", "r1")));
        assert_ne!(pool.process_of(to, &tick_at("A", "r1")), pool.process_of(to, &tick_at("A", "r2")), "control: one trait's two rows are two processes");
    }

    // A full mailbox refuses the next message instead of growing; the messages it holds stay.
    #[test]
    fn a_full_process_mailbox_refuses_the_next_message() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = Some(pool.sessions);
        fill_mailbox(&pool, &line(""));
        pool.mail(pool.process_of(to, &tick_message()), tick_message());
        assert_eq!(queue_len(&pool, &line("")), MAILBOX_BOUND);
        empty_mailbox(&pool, &line(""));
    }

    // Control: below the bound a message is held, and one process's full mailbox never refuses another's.
    #[test]
    fn control_a_mailbox_below_its_bound_holds_the_message_and_a_full_one_refuses_only_its_own() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = Some(pool.sessions);
        fill_mailbox(&pool, &line(""));
        let other = OwnerMessage::Tick { trait_name: "Line".to_string(), tick: "t".to_string(), rows: vec![("other".to_string(), "other".to_string())], due: false, context: Arc::default() };
        let held = pool.mail(pool.process_of(to, &other), other);
        assert!(held, "another row's mailbox was refused");
        empty_mailbox(&pool, &line(""));
        empty_mailbox(&pool, &line("other"));
    }

    /// `turn` runs a step on its kernel until the guard drops.
    fn stepping<'t>(turn: &'t crate::kernel::Turn<'_>) -> impl Drop + 't {
        turn.enter_unit(Arc::new(super::super::viewer_dispatch::RunContext::default()))
    }

    fn row_turn<'k>(kernel: &'k RuntimeKernel, row: &str) -> crate::kernel::Turn<'k> {
        kernel.message_turn(line(row))
    }

    // A row is a process: the message of row `k1` reaches a sibling row of its own kernel by a message, never by stepping it.
    #[test]
    fn a_rows_message_reaches_a_sibling_row_by_a_message_and_keeps_its_own_row() {
        let kernel = keyed_rows();
        let place = kernel.place_of_site("Line", "k1");
        let sibling = sibling_of(&kernel, place, "k1");
        assert!(matches!(row_turn(&kernel, "k1").unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Here));
        {
            assert!(matches!(row_turn(&kernel, "k1").detached().unit_owner("Line", Some(&sibling)).unwrap(), UnitOwner::Send(..)));
        }
        let turn = row_turn(&kernel, "k1");
        let _unit = stepping(&turn);
        assert!(matches!(turn.unit_owner("Line", Some(&sibling)), Err(KernelError::NestedCrossing(edge)) if edge.row.as_deref() == Some(sibling.as_str())), "a caller running a step on the callee's kernel without parking waits on itself");
        assert!(matches!(turn.unit_owner_in("Line", Some(&sibling), true, None).unwrap(), UnitOwner::Call(..)), "a caller that parks gives its thread up");
    }

    // A row kernel's turn reaches another row kernel's row by a call, a store call's work reaches the program's state by a
    // call, a store seam's step reaches a keyed row by a call: none steps in place.
    #[test]
    fn what_once_stepped_in_place_calls() {
        let kernel = keyed_rows();
        let place = kernel.place_of_site("Line", "k1");
        let elsewhere = row_elsewhere(&kernel, place);
        {
            let turn = kernel.message_turn(kernel.owner_of_site("Line", "k1"));
            let _unit = stepping(&turn);
            assert!(matches!(turn.unit_owner("Line", Some(&elsewhere)).unwrap(), UnitOwner::Call(..)));
        }
        {
            let turn = kernel.message_turn(frame("store-1"));
            let detached = kernel.message_turn(frame("store-1")).detached();
            let _unit = stepping(&turn);
            let _detached_unit = stepping(&detached);
            assert!(matches!(turn.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, ProcessId::Program)));
            assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
            assert!(matches!(detached.unit_owner("Desk", Some(crate::process_result::RUNTIME_SINGLETON)).unwrap(), UnitOwner::Call(_, ProcessId::Program)), "a frame's pass parks on its reply even when nobody waits on the frame");
        }
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner);
        let _unit = stepping(&turn);
        let _seam = turn.enter_store_seam();
        assert!(matches!(turn.unit_owner("Line", Some("k1")).unwrap(), UnitOwner::Call(..)));
    }

    // G-ORBITAL-CORE-422: a host asleep on the bell reads `owner_work_in_flight` when it rings, so whatever ends that work
    // rings after it has ended, with no turn left to ring for it.
    #[test]
    fn work_in_flight_that_ends_with_no_turn_left_rings_the_hosts_bell() {
        let kernel = served_on(true, serde_json::json!({ "name": "idle", "typeContractVersion": 1, "orbitals": [] }));
        let pool = Arc::clone(kernel.owner_pool());
        let bell = kernel.host_wake();
        let rings = |what: &str, end: &mut dyn FnMut()| {
            let before = bell.generation();
            end();
            assert_ne!(bell.generation(), before, "{what} ended and rang nothing");
        };
        let who = ProcessId::viewer("bo");
        pool.procs.with_or_new(&who, |proc| proc.asking += 1);
        let mut asking = Some(AskingHold { pool: Arc::clone(&pool), process: who });
        rings("an ask", &mut || drop(asking.take()));
        assert!(!kernel.owner_work_in_flight());
        let mut open = Some(pool.viewer_dispatches_reply_to());
        assert!(kernel.owner_work_in_flight());
        rings("a dispatch's open reply", &mut || drop(open.take()));
        assert!(!kernel.owner_work_in_flight());
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "rest".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() };
        let mut turn = Some(turn);
        rings("a park's wake", &mut || pool.park_until(ProcessId::Program, turn.take().unwrap(), None, None, |wake| wake()));
    }

    // P-058 L1: a turn of the program's mailbox parked on a store call holds that mailbox: its other messages wait; the rest
    // of the turn goes to the front of the mailbox past its bound once the call's reply lands, and runs; once it has given the
    // hold back, the others run again.
    #[test]
    fn a_parked_program_turn_holds_its_mailbox_and_its_rest_bypasses_a_full_mailbox() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-held".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = kernel.store_calls.own(&ask);
        fill_mailbox(&pool, &ProcessId::Program);
        let hold = kernel.program_turn().hold_parked_owner(None);
        assert!(hold.as_ref().is_some_and(|hold| hold.process == ProcessId::Program));
        assert_eq!(kernel.owner_hold_count(), 1);
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "held".into(), viewer: false, completion: false, session_turn: hold, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() };
        pool.park(ProcessId::Program, turn, None, &call);
        let runnable = |pool: &OwnerPool| {
            pool.procs.with(&ProcessId::Program, |proc| pool.runnable_at(proc, None, None)).flatten()
        };
        assert_eq!(runnable(&pool), None, "a message of a held mailbox ran");
        call.give_up();
        let rest = {
            pool.procs
                .with(&ProcessId::Program, |proc| {
                    assert_eq!(proc.queue.len(), MAILBOX_BOUND + 1, "the parked turn's rest was refused by the bound");
                    assert!(matches!(proc.queue.front(), Some(OwnerMessage::Continue(turn, _)) if turn.resume.is_some()));
                    assert_eq!(pool.runnable_at(proc, None, None), Some(0), "the held mailbox's own rest did not run first");
                    proc.queue.pop_front()
                })
                .expect("the program's mailbox")
        };
        drop(rest);
        assert_eq!(kernel.owner_hold_count(), 0, "the rest's hold was not given back");
        assert_eq!(runnable(&pool), Some(0), "the mailbox's other messages stay postponed");
        empty_mailbox(&pool, &ProcessId::Program);
    }

    // P-058 L6: a row's parked turn holds that row's mailbox only: another row of the same kernel runs meanwhile, the held
    // row's messages wait; once the hold is given back they run.
    #[test]
    fn a_parked_row_turn_holds_only_its_own_row() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = kernel.place_of_site("Line", "k1");
        let other = sibling_of(&kernel, to, "k1");
        let hold = row_turn(&kernel, "k1").hold_parked_owner(None);
        assert!(hold.as_ref().is_some_and(|hold| hold.process == line("k1")));
        assert_eq!((kernel.owner_hold_count(), kernel.row_hold_count()), (0, 1));
        let deliver = |row: &str| OwnerMessage::Deliver(Box::new(SentUnit::resting_at("Line", row)));
        {
            for row in ["k1", other.as_str()] {
                pool.procs.with_or_new(&line(row), |proc| {
                    proc.queued = true;
                    proc.queue.push_back(deliver(row));
                });
            }
        }
        let runnable = |row: &str| {
            pool.procs.with(&line(row), |proc| pool.runnable_at(proc, None, None)).flatten()
        };
        assert_eq!(runnable("k1"), None, "the held row ran");
        assert_eq!(runnable(&other), Some(0), "a held row held its kernel");
        empty_mailbox(&pool, &line("k1"));
        empty_mailbox(&pool, &line(&other));
        drop(hold);
        assert_eq!(kernel.row_hold_count(), 0, "the row's hold was not given back");
    }

    /// What `reach` is told on a Program message posted for `posted_for`, while row `k1` waits on `waited`.
    fn reaching_an_asking_row<T>(waited: super::process_drive::AskId, posted_for: Option<super::process_drive::AskId>, reach: impl FnOnce(&crate::kernel::Turn<'_>) -> T) -> T {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        pool.procs.with_or_new(&line("k1"), |proc| {
            proc.asking = 1;
            proc.answering.push(waited);
        });
        let mut mailbox = MailboxTurn::new(pool.id(), None, MessageKind::Other, ProcessId::Program);
        Arc::get_mut(&mut mailbox).expect("unshared").for_ask = posted_for;
        let reached = reach(&kernel.mailbox_turn(mailbox));
        pool.procs.with(&line("k1"), |proc| {
            proc.asking = 0;
            proc.answering.clear();
        });
        reached
    }

    fn call_to_an_asking_row(waited: super::process_drive::AskId, posted_for: Option<super::process_drive::AskId>) -> Result<UnitOwner, KernelError> {
        reaching_an_asking_row(waited, posted_for, |turn| turn.unit_owner("Line", Some("k1")))
    }

    #[test]
    fn posted_work_that_calls_the_row_waiting_for_it_is_refused_as_a_self_wait() {
        let ask = super::process_drive::AskId::mint();
        let told = reaching_an_asking_row(ask, Some(ask), |turn| {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            match turn.start_dispatch("Line", Some("k1"), "WORK", Value::Null, None, None) {
                Ok(crate::resumable::Progress::Await { continuation, .. }) => match continuation.parked_on_owner_call().and_then(|slot| slot.take()) {
                    Some(Ok(Err(error))) => format!("{error:?}"),
                    _ => String::new(),
                },
                Ok(crate::resumable::Progress::Done(outcomes)) => format!("{outcomes:?}"),
                Err(error) => format!("{error:?}"),
            }
        });
        assert!(told.contains("SelfWait") && told.contains("EXEC-CONC-14"), "{told}");
    }

    #[test]
    fn control_a_call_to_a_row_that_waits_on_other_work_is_made() {
        let (waited, other) = (super::process_drive::AskId::mint(), super::process_drive::AskId::mint());
        assert!(matches!(call_to_an_asking_row(waited, Some(other)), Ok(UnitOwner::Call(..))));
        assert!(matches!(call_to_an_asking_row(waited, None), Ok(UnitOwner::Call(..))));
    }

    /// Whether a dispatch sent for an ask of a `sender`-tick firing is refused at row `k1`, which waits for `Driver.t`.
    fn dispatch_to_a_row_waiting_for_a_tick(sender: (String, String)) -> bool {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = super::process_drive::AskId::mint();
        let origin = Origin::root().also(Work::Program).also(Work::Tick(sender.0, sender.1));
        pool.askers.lock().push(Asker { ask, process: ProcessId::Program, origin, wait: None });
        held_mailbox(&pool, &line("k1"));
        pool.procs.with(&line("k1"), |proc| proc.asking = 1);
        let (waited_trait, waited_tick) = driver_tick();
        assert!(pool.wait_on(&line("k1"), 1, vec![Work::Tick(waited_trait, waited_tick)]).is_empty());
        let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, |_| {
            unreachable!("a held mailbox runs nothing")
        });
        let mut dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start);
        dispatch.for_ask = Some(ask);
        let thread = super::super::viewer_dispatch::ViewerThread { context: Arc::default() };
        let waiting = pool.resend(&super::super::viewer_dispatch::Resend { to: line("k1"), viewer: "ana".to_string(), thread }, dispatch);
        let (told, heard) = std::sync::mpsc::channel();
        waiting.when_ready(move |result| {
            let _ = told.send(result.is_err());
        });
        let refused = heard.try_recv().unwrap_or(false);
        pool.procs.with(&line("k1"), |proc| {
            proc.asking = 0;
            proc.waits.clear();
        });
        empty_mailbox(&pool, &line("k1"));
        refused
    }

    #[test]
    fn a_dispatch_for_the_waited_firings_ask_is_refused_as_a_self_wait() {
        assert!(dispatch_to_a_row_waiting_for_a_tick(driver_tick()));
    }

    #[test]
    fn control_a_dispatch_for_another_firings_ask_waits_in_the_mailbox() {
        assert!(!dispatch_to_a_row_waiting_for_a_tick(("Other".to_string(), "t".to_string())));
    }

    #[test]
    fn a_pending_call_not_landed_reports_a_self_wait() {
        let kernel = served_here();
        let pending = PendingCall { slot: Arc::new(CalledSlot::default()), pool: Arc::downgrade(kernel.owner_pool()) };
        assert!(pending.landed().is_err(), "a reply was read that never landed");
    }

    // The canonical order: a call before any other message of its callee, the caller's resume right after the reply, other
    // messages in arrival order.
    #[test]
    fn the_calling_thread_scheduler_picks_a_call_before_other_mail() {
        struct Named(&'static str, u8, Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl Runnable for Named {
            fn turn(&self) -> TurnEnd {
                self.2.lock().unwrap().push(self.0);
                TurnEnd::Empty
            }
            fn label(&self) -> String {
                self.0.to_string()
            }
            fn abandoned(&self) {}
            fn rank(&self) -> u8 {
                self.1
            }
        }
        let ran: Arc<std::sync::Mutex<Vec<&'static str>>> = Arc::default();
        let outer: super::super::scheduler::Ready = Arc::new(Named("first", 1, ran.clone()));
        let second: super::super::scheduler::Ready = Arc::new(Named("second", 1, ran.clone()));
        let call: super::super::scheduler::Ready = Arc::new(Named("call", 0, ran.clone()));
        let third: super::super::scheduler::Ready = Arc::new(Named("third", 1, ran.clone()));
        let queue = Arc::new(super::super::scheduler::here::HereQueue::default());
        queue.offer(outer);
        queue.settle();
        assert_eq!(*ran.lock().unwrap(), ["first"], "an offer runs when a thread waits and drains");
        struct Burst(Arc<super::super::scheduler::here::HereQueue>, Vec<super::super::scheduler::Ready>);
        impl Runnable for Burst {
            fn turn(&self) -> TurnEnd {
                for run in &self.1 {
                    self.0.offer(Arc::clone(run));
                }
                TurnEnd::Empty
            }
            fn label(&self) -> String {
                "burst".to_string()
            }
            fn abandoned(&self) {}
        }
        ran.lock().unwrap().clear();
        queue.offer(Arc::new(Burst(Arc::clone(&queue), vec![second, third, call])));
        queue.settle();
        assert_eq!(*ran.lock().unwrap(), ["call", "second", "third"]);
    }

    fn served_here() -> Arc<RuntimeKernel> {
        served_on(true, json!({ "name": "frames", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Driver", "linkedEntity": "Ask",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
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
        kernel.program_turn().get_state("Desk", None).map(|state| state.current_state).unwrap_or_default()
    }

    /// EXEC-QUEUE-9 / EXEC-CONC-11 (messages survey D3): a delivery a full row mailbox refuses reaches its emitter as
    /// `DELIVERY_REJECTED` `mailbox-full`, as a refused call reaches its caller.
    #[test]
    fn a_full_mailbox_refuses_a_sent_delivery_back_to_its_emitter() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = kernel.place_of_site("Line", "k1");
        assert!(to.is_some(), "the keyed row is a row kernel's");
        fill_mailbox(&pool, &line("k1"));
        let sent = {
            kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap())
        };
        let refused = queue_len(&pool, &line("k1")) == MAILBOX_BOUND;
        empty_mailbox(&pool, &line("k1"));
        assert!(sent.is_ok(), "the emitting dispatch failed: {}", sent.err().map(|error| error.to_string()).unwrap_or_default());
        assert!(refused, "the full mailbox took the delivery");
        until("the emitter heard its delivery refused as mailbox-full", || desk_state(&kernel) == "full");
    }

    /// Control (EXEC-CONC-13): a call a full mailbox refuses is answered with the refusal: a viewer's unit on the keyed row,
    /// a call to the row's kernel, fails naming the full mailbox.
    #[test]
    fn control_a_full_mailbox_answers_a_refused_call_with_the_refusal() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(kernel.owner_pool());
        fill_mailbox(&pool, &line("k1"));
        let called = {
            let turn = kernel.host_turn(Some("viewer"));
            turn.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap())
        };
        empty_mailbox(&pool, &line("k1"));
        let error = match called {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the refused call was stepped"),
        };
        assert!(error.contains("mailbox is full"), "{error}");
    }

    fn envelope_to(trait_name: &str, id: &str) -> orbital_core_base::envelope::Envelope {
        let at = |instance: &str| orbital_core_base::envelope::InstanceRef { instance: instance.into(), orbital: "Work".into(), trait_name: Some(trait_name.into()) };
        orbital_core_base::envelope::Envelope { id: id.into(), from: at("api"), to: at("web"), event: "GO".into(), payload: Value::Null, causal_id: "c".into(), hop: 1, seq: 0, listen: None }
    }

    /// P-058 step 11 W13 (a routed unit is a kernel process): an envelope posted to a unit's kernel is a message of its
    /// program process, so the program's full mailbox refuses it and its verdict says `mailbox-full`, as a refused call
    /// is answered with the refusal.
    #[test]
    fn a_full_program_mailbox_refuses_a_posted_envelope_as_mailbox_full() {
        let kernel = rejecting_rows();
        let pool = Arc::clone(kernel.owner_pool());
        fill_mailbox(&pool, &ProcessId::Program);
        let verdict = kernel.post_envelope(envelope_to("Desk", "e1")).wait();
        empty_mailbox(&pool, &ProcessId::Program);
        assert_eq!(
            verdict,
            orbital_core_base::envelope::EnvelopeVerdict::Rejected(orbital_core_base::envelope::DeliverRefusal { kind: orbital_core_base::envelope::DeliverRefusalKind::MailboxFull, id: "e1".into() })
        );
    }

    /// Control: with room in the program's mailbox the posted envelope runs there and is accepted.
    #[test]
    fn control_a_posted_envelope_with_room_runs_on_the_program_process_and_is_accepted() {
        let kernel = rejecting_rows();
        let verdict = kernel.post_envelope(envelope_to("Desk", "e1")).wait();
        assert_eq!(verdict, orbital_core_base::envelope::EnvelopeVerdict::Accepted);
    }

    /// Control (EXEC-QUEUE-9): a refusal the sending kernel makes itself (a key that is no row) reaches the emitter as
    /// `DELIVERY_REJECTED`, so the emitter's listen is live.
    #[test]
    fn control_a_refusal_the_sender_makes_itself_reaches_the_emitter() {
        let kernel = rejecting_rows();
        kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "" })).unwrap()).unwrap();
        assert_eq!(desk_state(&kernel), "invalid");
    }

    // A full frame mailbox refuses a driver's pass by failing the ask's call, so its asker never waits on it.
    #[test]
    fn a_full_frame_mailbox_fails_a_refused_pass() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-full".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = kernel.store_calls.own(&ask);
        {
            let _hold = running_store_call(&pool, "store-full");
            fill_store_call(&pool, MAILBOX_BOUND);
            let driver = kernel.program_turn().idle_continuation();
            let pass = OwnerMessage::Pass(Box::new(super::super::store_park::DriverPass { driver, call: call.clone(), context: Arc::default(), origin: Origin::root() }));
            let to = Some(pool.store_call_scheduler("store-full"));
            pool.mail(pool.process_of(to, &pass), pass);
            clear_store_call(&pool);
        }
        assert!(call.ready(), "the refused pass's call was not ended");
        assert!(matches!(call.reply(), Some(Err(super::call::Down::Refused(why))) if why.contains("mailbox is full")));
        assert_eq!(kernel.store_call_mailbox_count(), 0);
    }

    fn frame(key: &str) -> ProcessId {
        ProcessId::store_call(key)
    }

    /// Mail a frame's completion to the held frame `store-full`, as a host's answer to its ask is.
    fn mail_to_store_call(pool: &Arc<OwnerPool>, message: OwnerMessage) -> bool {
        mail_to_store_call_of(pool, "store-full", message)
    }

    fn fill_store_call(pool: &OwnerPool, messages: usize) {
        pool.procs.with(&frame("store-full"), |proc| proc.queue.extend((0..messages).map(|_| refused_completion("k")))).expect("the held frame");
    }

    fn clear_store_call(pool: &OwnerPool) {
        clear_store_call_of(pool, "store-full");
    }

    // M1 (P-058 B1): a store call is a process in the pool's one mailbox table, held, queued and counted as any process is.
    #[test]
    fn a_store_call_is_a_process_in_the_pools_one_mailbox_table() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let _hold = running_store_call(&pool, "store-9");
        assert!(mail_to_store_call_of(&pool, "store-9", refused_completion("k")));
        {
            pool.procs
                .with(&frame("store-9"), |proc| {
                    assert_eq!(proc.queue.len(), 1);
                    assert!(proc.queued, "a running frame's mailbox keeps what is sent to it until its run takes it");
                })
                .expect("the frame's mailbox is in the process table");
            assert_eq!(pool.place_of(&frame("store-9")), Some(pool.store_call_scheduler("store-9")));
        }
        assert_eq!(kernel.store_call_mailbox_count(), 1);
        clear_store_call_of(&pool, "store-9");
    }

    // A resume reaching a mailbox that is already queued ranks it first at the pick, ahead of an earlier mailbox of the same
    // rank, and the rank falls back once the resume is taken (EXEC-CONC-2): read from the mailbox's rank cell.
    #[test]
    fn a_resume_arriving_at_a_queued_mailbox_is_picked_before_an_earlier_mailbox_of_its_rank() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let (earlier, later) = (line("k1"), line("k2"));
        {
            for (id, row) in [(&earlier, "k1"), (&later, "k2")] {
                pool.procs.with_or_new(id, |proc| {
                    proc.queued = true;
                    proc.put(OwnerMessage::Deliver(Box::new(SentUnit::resting_at("Line", row))), Deposit::PastBound);
                });
            }
        }
        let runs = [pool.proc_run(earlier.clone()), pool.proc_run(later.clone())];
        let ranks = || runs.iter().map(|run| run.rank()).collect::<Vec<u8>>();
        assert_eq!(ranks(), [1, 1]);
        let resume = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "rest".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: Some(Resume { landed_ns: 0 }), parked_ns: 0, asked: None, origin: Origin::root() };
        pool.procs.with(&later, |proc| proc.put(OwnerMessage::Continue(Box::new(resume), None), Deposit::PastBound)).expect("the later mailbox");
        assert_eq!(ranks(), [1, 0]);
        assert_eq!(super::super::scheduler::pick::pick(ranks().into_iter().zip(0u64..)), Some(1), "the mailbox the resume reached runs before the earlier one");
        pool.procs.with(&later, |proc| proc.take(1)).expect("the later mailbox");
        assert_eq!(ranks(), [1, 1]);
        for id in [&earlier, &later] {
            pool.procs.with_or_new(id, |proc| {
                proc.queue.clear();
                proc.queued = false;
            });
        }
    }

    /// Post `then` to the program's process as the continuation of a dispatch that has already replied.
    fn continue_posted(kernel: &Arc<RuntimeKernel>, then: impl FnOnce() + Send + 'static) {
        let replied = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
        replied.then_posted(Arc::clone(kernel), None, Box::new(move |_| then()));
    }

    #[test]
    fn two_answer_continuations_of_one_process_run_in_arrival_order() {
        let kernel = served();
        let (tx, rx) = std::sync::mpsc::channel();
        let posted = Arc::clone(&kernel);
        kernel.post_host_run(None, false, Box::new(move |_| {
            for name in ["first", "second"] {
                let tx = tx.clone();
                continue_posted(&posted, move || tx.send(name).expect("the test still listens"));
            }
        }));
        kernel.settle_host_work();
        let ran: Vec<&str> = (0..2).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a continuation ran")).collect();
        assert_eq!(ran, ["first", "second"]);
    }

    #[test]
    fn control_an_answer_continuation_runs_before_ordinary_mail() {
        let kernel = served();
        let (tx, rx) = std::sync::mpsc::channel();
        let posted = Arc::clone(&kernel);
        kernel.post_host_run(None, false, Box::new(move |_| {
            let mail = tx.clone();
            posted.post_host_run(None, false, Box::new(move |_| mail.send("mail").expect("the test still listens")));
            continue_posted(&posted, move || tx.send("answer").expect("the test still listens"));
        }));
        kernel.settle_host_work();
        let ran: Vec<&str> = (0..2).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).expect("both ran")).collect();
        assert_eq!(ran, ["answer", "mail"]);
    }

    #[test]
    fn two_parked_turns_of_one_process_resume_in_the_order_they_were_resumed() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let id = line("k1");
        pool.procs.with_or_new(&id, |proc| proc.queued = true);
        for (what, how) in [("first", Deposit::Front), ("second", Deposit::Front), ("yielded", Deposit::Next)] {
            let turn = YieldedTurn { what: what.into(), ..parked_turn(kernel.program_turn().idle_continuation()) };
            pool.send_front(id.clone(), Box::new(turn), None, how);
        }
        let order = pool.procs.with(&id, |proc| {
            let order: Vec<String> = proc.queue.iter().filter_map(|message| match message {
                OwnerMessage::Continue(turn, _) => Some(turn.what.clone()),
                _ => None,
            }).collect();
            while proc.take(0).is_some() {}
            proc.queued = false;
            order
        });
        assert_eq!(order.expect("the mailbox"), ["yielded", "first", "second"]);
    }

    /// Post each `(name, resume)` run to the program's process from a turn of it, and answer the order they ran in.
    fn ran_order(runs: [(&'static str, bool); 2]) -> Vec<&'static str> {
        let kernel = served();
        let (tx, rx) = std::sync::mpsc::channel();
        let posted = Arc::clone(&kernel);
        kernel.post_host_run(None, false, Box::new(move |_| {
            for (name, resume) in runs {
                let tx = tx.clone();
                posted.post_host_run(None, resume, Box::new(move |_| tx.send(name).expect("the test still listens")));
            }
        }));
        kernel.settle_host_work();
        (0..2).map(|_| rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a run ran")).collect()
    }

    #[test]
    fn two_announced_mounts_of_one_process_settle_in_order() {
        assert_eq!(ran_order([("first", true), ("second", true)]), ["first", "second"]);
    }

    #[test]
    fn control_a_front_deposit_still_runs_before_ordinary_mail() {
        assert_eq!(ran_order([("mail", false), ("resume", true)]), ["resume", "mail"]);
    }

    fn served_frame(frame: &str) -> Work {
        Work::Frame(Arc::from(frame))
    }

    /// Whether the tick pass may wait for `Driver.t` when asked from the turn that runs the rest of a turn that is part
    /// of `part_of`, while the program waits on store call `f`.
    fn resumed_rest_may_await_the_tick(part_of: Option<Work>) -> bool {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        let to = kernel.place_of_site("Line", "k1");
        pool.procs.with_or_new(&row, |proc| proc.queued = true);
        pool.procs.with_or_new(&ProcessId::Program, |proc| proc.waits.push((u64::MAX, vec![served_frame("f")])));
        let mut parking = MailboxTurn::new(pool.id(), to, MessageKind::Other, row.clone());
        let tags = Arc::get_mut(&mut parking).expect("unshared");
        if let Some(work) = part_of {
            tags.origin = tags.origin.also(work);
        }
        kernel.park_turn(&kernel.mailbox_turn(parking), parked_turn(kernel.program_turn().idle_continuation()));
        let rest = pool.procs.with(&row, |proc| proc.take(0)).flatten().expect("the rest is queued");
        let resumed = pool.tagged_mailbox_turn(to, MessageKind::Other, row.clone(), &rest);
        let ask = super::super::process_drive::AskId::mint();
        let entry = pool.note_asking(&kernel.mailbox_turn(resumed), row.clone(), ask);
        let may = pool.await_tick(ask, &driver_tick());
        drop((entry, rest));
        pool.procs.with(&ProcessId::Program, |proc| proc.waits.clear());
        pool.procs.with(&row, |proc| proc.queued = false);
        may
    }

    #[test]
    fn a_resumed_rest_keeps_the_store_call_and_firing_of_the_turn_that_parked() {
        assert!(!resumed_rest_may_await_the_tick(Some(served_frame("f"))), "the store call it serves was lost");
        let (trait_name, tick) = driver_tick();
        assert!(!resumed_rest_may_await_the_tick(Some(Work::Tick(trait_name, tick))), "the firing it is a chain of was lost");
    }

    #[test]
    fn control_a_resumed_rest_of_an_untagged_turn_carries_no_tag() {
        assert!(resumed_rest_may_await_the_tick(None));
    }

    /// Whether the turn that steps a unit called by a turn that serves `serves` is part of store call `f`.
    fn called_turn_serves(serves: Option<&'static str>) -> bool {
        let (done, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = keyed_rows();
            let pool = Arc::clone(kernel.owner_pool());
            let row = line("k1");
            let to = kernel.place_of_site("Line", "k1");
            pool.procs.with_or_new(&row, |proc| proc.queued = true);
            let from = Some(pool.session_scheduler("viewer"));
            let mut sending = MailboxTurn::new(pool.id(), from, MessageKind::Other, ProcessId::viewer("viewer"));
            if let Some(frame) = serves {
                let tags = Arc::get_mut(&mut sending).expect("unshared");
                tags.origin = tags.origin.also(served_frame(frame));
            }
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            let parked = kernel.mailbox_turn(sending).start_dispatch("Line", Some("k1"), "WORK", Value::Null, None, None);
            let call = pool.procs.with(&row, |proc| proc.take(0)).flatten().expect("the call is queued");
            let called = pool.tagged_mailbox_turn(to, MessageKind::Other, row.clone(), &call);
            drop((call, parked));
            pool.procs.with(&row, |proc| proc.queued = false);
            let _ = done.send(called.origin.part_of(&served_frame("f")));
        });
        got.recv_timeout(std::time::Duration::from_secs(5)).expect("the call is sent and its sender does not wait in place")
    }

    #[test]
    fn a_called_units_turn_keeps_the_store_call_of_the_turn_that_called() {
        assert!(called_turn_serves(Some("f")), "the store call it serves was lost");
    }

    #[test]
    fn control_a_called_units_turn_of_an_untagged_caller_carries_no_store_call() {
        assert!(!called_turn_serves(None));
    }

    /// `Asker`'s `GO`, run by the program on a turn tagged `serves`, dispatches `Desk.Target.HIT` to session `v`, which a
    /// held turn waiting on store call `f` occupies when `held`. Answers how many messages that session is left with.
    fn own_dispatch_left_queued(serves: &'static str, held: bool) -> usize {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = served_on(true, json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", "Desk.Target.HIT", {}, { "emit": { "success": "DONE", "failure": "REFUSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                    { "name": "Target", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HIT", "input": true, "payloadSchema": [] }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "HIT" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] }));
            kernel.viewer_owner("v").expect("a served program has session kernels");
            let pool = Arc::clone(kernel.owner_pool());
            let session = ProcessId::viewer("v");
            if held {
                pool.procs.with_or_new(&session, |proc| {
                    proc.held += 1;
                    proc.waits.push((u64::MAX, vec![served_frame("f")]));
                });
            }
            let start = super::super::viewer_dispatch::event_start("Asker".to_string(), Some(crate::process_result::RUNTIME_SINGLETON.to_string()), "GO".to_string(), Value::Null, None, None, None);
            let mut go = super::super::viewer_dispatch::ViewerDispatch::new(Some("v".to_string()), None, start);
            go.origin = Origin::root().also(served_frame(serves));
            let reply = kernel.program_turn().post_dispatch(go, super::super::viewer_dispatch::PostTo::Program);
            reply.wait().expect("the asker is answered");
            let _ = done.send(pool.procs.with(&session, |proc| proc.queue.len()).unwrap_or(0));
        });
        result.recv_timeout(std::time::Duration::from_secs(10)).expect("the dispatch ends: a wait cycle was not refused")
    }

    // EXEC-CONC-14: a dispatch made while serving a store call carries it, so a cycle through it is refused.
    #[test]
    fn a_dispatch_made_while_serving_a_store_call_is_refused_where_that_call_is_waited_on() {
        assert_eq!(own_dispatch_left_queued("f", true), 0);
    }

    #[test]
    fn control_a_dispatch_serving_a_store_call_nobody_waits_on_is_delivered() {
        assert_eq!(own_dispatch_left_queued("f", false), 0);
    }

    fn parked_turn(continuation: crate::resumable::DispatchContinuation) -> YieldedTurn {
        YieldedTurn { continuation, held: None, what: "parked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() }
    }

    // EXEC-CONC-9a: a turn parked with no reply left to wait on is ready. Its rest is its process's next message, ahead of
    // the other mail, and nothing of it runs on the parking turn's stack.
    #[test]
    fn a_turn_parked_with_nothing_to_wait_on_resumes_through_its_mailbox_front() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        pool.procs.with_or_new(&row, |proc| {
            proc.queued = true;
            proc.put(tick_message(), Deposit::PastBound);
        });
        let turn = row_turn(&kernel, "k1");
        let rest = parked_turn(kernel.program_turn().idle_continuation());
        let dispatch = rest.continuation.dispatch_id();
        kernel.park_turn(&turn, rest);
        pool.procs.with(&row, |proc| {
            assert_eq!(proc.queue.len(), 2, "the rest was not queued on its process");
            assert!(matches!(proc.queue.front(), Some(OwnerMessage::Continue(rest, _)) if rest.continuation.running && rest.continuation.dispatch_id() == dispatch), "the rest is not the front message");
            while proc.take(0).is_some() {}
            proc.queued = false;
        });
        assert_eq!(turn.rest(), (Some(dispatch), false));
        assert_eq!(kernel.parked_call_count(), 0);
    }

    // Control: a turn whose child waits on an open store call parks, and its mailbox gets nothing.
    #[test]
    fn a_turn_parked_on_an_open_child_stays_parked() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        pool.procs.with_or_new(&row, |proc| proc.queued = true);
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-child".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = kernel.store_calls.own(&ask);
        let mut child = kernel.program_turn().idle_continuation();
        child.store = Some(Box::new(crate::resumable::StoreLeg { ask, driver: None, call, seed: None, round: None }));
        let mut parent = kernel.program_turn().idle_continuation();
        parent.children.push_back(child);
        kernel.park_turn(&row_turn(&kernel, "k1"), parked_turn(parent));
        assert_eq!(kernel.parked_call_count(), 1, "the turn did not park");
        assert_eq!(pool.procs.with(&row, |proc| proc.queue.len()), Some(0), "a turn with an open child was queued");
        pool.parked.lock().turns.clear();
        pool.procs.with_or_new(&row, |proc| proc.queued = false);
    }

    /// `key`'s frame mailbox marked as running, so what is sent to it queues and no scheduler takes it until the mark drops.
    fn running_store_call(pool: &Arc<OwnerPool>, key: &str) -> impl Drop {
        struct Running(Arc<OwnerPool>, ProcessId);
        impl Drop for Running {
            fn drop(&mut self) {
                self.0.procs.with(&self.1, |proc| {
                    proc.queued = false;
                    while proc.take(0).is_some() {}
                });
                self.0.procs.retire(&self.1);
            }
        }
        pool.procs.with_or_new(&frame(key), |proc| proc.queued = true);
        Running(Arc::clone(pool), frame(key))
    }

    fn mail_to_store_call_of(pool: &Arc<OwnerPool>, key: &str, message: OwnerMessage) -> bool {
        pool.mail(frame(key), message)
    }

    fn clear_store_call_of(pool: &OwnerPool, key: &str) {
        pool.procs.with(&frame(key), |proc| while proc.take(0).is_some() {});
    }

    fn refused_completion(key: &str) -> OwnerMessage {
        OwnerMessage::Completion(OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: true, entity_id: "store-full".into(), emit: Default::default() }, key: key.into(), kind: CompletionKind::Ended, receipt: None, receiver: frame(key), context: Arc::default() })
    }

    fn booked_completion(receiver: ProcessId, session: Option<&str>) -> OwnerMessage {
        let context = Arc::new(crate::kernel::viewer_dispatch::RunContext::at_boundary(session.map(Arc::from)));
        OwnerMessage::Completion(OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "Driver".into(), follow_on: true, entity_id: "row-1".into(), emit: Default::default() }, key: "k".into(), kind: CompletionKind::Ended, receipt: None, receiver, context })
    }

    #[test]
    fn a_completion_goes_to_the_receiver_booked_at_its_ask_even_when_its_context_session_differs() {
        let kernel = served();
        let pool = kernel.owner_pool();
        let booked = ProcessId::viewer("ana");
        assert_eq!(pool.process_of(Some(0), &booked_completion(booked.clone(), Some("bo"))), booked);
    }

    #[test]
    fn control_a_completion_booked_for_the_program_goes_to_the_program_whatever_its_context_session() {
        let kernel = served();
        let pool = kernel.owner_pool();
        assert_eq!(pool.process_of(Some(0), &booked_completion(ProcessId::Program, Some("bo"))), ProcessId::Program);
        assert_eq!(pool.process_of(Some(0), &booked_completion(ProcessId::Program, None)), ProcessId::Program);
    }

    /// The call of `store-full`, whose frame mailbox is held, then `send` sent while the mailbox holds `fill` messages.
    fn call_after_a_send_to_a_frame_holding(fill: usize, send: impl FnOnce(&Arc<OwnerPool>)) -> (Arc<RuntimeKernel>, super::super::store_park::StoreCall) {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-full".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
        let call = kernel.store_calls.own(&ask);
        {
            let _hold = running_store_call(&pool, "store-full");
            fill_store_call(&pool, fill);
            send(&pool);
            clear_store_call(&pool);
        }
        (kernel, call)
    }

    // EXEC-CALL-1: a frame completion a full mailbox refuses ends the call its key names, refused, so its asker does not
    // wait for an answer that will not run.
    #[test]
    fn a_full_frame_mailbox_ends_the_call_of_a_refused_completion() {
        let (_kernel, call) = call_after_a_send_to_a_frame_holding(MAILBOX_BOUND, |pool| {
            mail_to_store_call(pool, refused_completion("store-full"));
        });
        assert!(call.ready(), "the refused completion's call was not ended");
        assert!(matches!(call.reply(), Some(Err(super::call::Down::Refused(why))) if why.contains("mailbox is full")));
    }

    #[test]
    fn control_a_frame_completion_a_mailbox_has_room_for_leaves_its_call_open() {
        let (_kernel, call) = call_after_a_send_to_a_frame_holding(0, |pool| {
            mail_to_store_call(pool, refused_completion("store-full"));
        });
        assert!(!call.ready(), "a completion that was not refused ended its call");
    }

    // A call whose message is dropped unrun (its owner or its mailbox went) wakes its caller with a failure, and the
    // call counts return to zero.
    #[test]
    fn an_owner_call_dropped_unanswered_wakes_its_caller_with_a_failure() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(&kernel.owners);
        let slot = Arc::new(CalledSlot::default());
        pool.calls.lock().open += 1;
        drop(OwnerCall::new(Arc::clone(&slot), &pool, &kernel.program_turn()));
        assert!(super::super::scheduler::host_wait::wait_for_reply(Some(&pool), &slot).expect("outside a turn").is_err(), "the caller was not woken with a failure");
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    fn driver_tick() -> (String, String) {
        ("Driver".to_string(), "t".to_string())
    }

    /// A firing of `Driver.t` with `chains` chains, one of them parked on a host ask as `run_taken` leaves it.
    fn parked_tick_turn(chains: usize) -> (Arc<RuntimeKernel>, HostParked) {
        let kernel = served_here();
        kernel.owners.due_ticks.book.lock().open.insert(driver_tick(), chains);
        let message = kernel.message_turn(ProcessId::Program);
        let parked = kernel.park_for_host(&message, parked_turn(kernel.program_turn().idle_continuation()), None, true);
        let firing = Firing { tick: driver_tick(), resumed: None, part: false };
        assert!(!matches!(kernel.owners.due_ticks.ended(Some(firing), message.rest().0), FiringStep::Done), "control: a parked chain keeps the firing open");
        drop(message);
        (kernel, parked)
    }

    fn open_chains(kernel: &RuntimeKernel) -> Option<usize> {
        kernel.owners.due_ticks.book.lock().open.get(&driver_tick()).copied()
    }

    #[test]
    fn a_dropped_parked_tick_turn_ends_its_firing_and_the_tick_fires_again() {
        let (kernel, parked) = parked_tick_turn(1);
        assert_eq!(kernel.send_due_tick("Driver", "t"), DueTickSent::Coalesced);
        drop(parked);
        kernel.settle_host_work();
        assert_eq!(open_chains(&kernel), None, "the dropped turn's firing stayed open");
        held_mailbox(kernel.owner_pool(), &ProcessId::Program);
        assert_eq!(kernel.send_due_tick("Driver", "t"), DueTickSent::Sent);
        empty_mailbox(kernel.owner_pool(), &ProcessId::Program);
    }

    #[test]
    fn control_a_parked_tick_turn_answered_normally_ends_its_firing_once() {
        let (kernel, parked) = parked_tick_turn(2);
        parked.answer(Vec::new());
        kernel.settle_host_work();
        assert_eq!(open_chains(&kernel), Some(1), "the other chain's count was taken too, or none was");
    }

    #[test]
    fn an_abandoned_flight_of_a_tick_pass_leaves_the_tick_able_to_fire() {
        let config = crate::config::KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..Default::default() };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
        kernel.serve_here();
        kernel.answer_calls_by_host();
        let program = json!({ "name": "ticked", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Pulse", "linkedEntity": "Beat",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "beat", "interval": 1, "runsInBackground": true, "effects": [["call-service", "svc", "work", {}]] }] }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Pulse" }] }] }] });
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let fire = || {
            let token = kernel.host_token().expect("a host-answered kernel has a runner");
            let (sent, reply) = kernel.post_due_tick("Pulse", "beat", token, None);
            kernel.settle_host_work();
            (token, sent, reply)
        };
        let (token, sent, _abandoned) = fire();
        assert_eq!(sent, DueTickSent::Sent);
        assert!(!kernel.posted_requests(token).is_empty(), "control: the tick is parked on the host");
        kernel.drop_posted(token);
        kernel.settle_host_work();
        assert!(!kernel.due_ticks_open(), "the abandoned turn's firing stayed open");
        let (token, sent, _reply) = fire();
        assert_eq!(sent, DueTickSent::Sent);
        kernel.drop_posted(token);
        kernel.settle_host_work();
    }

    // P5-4: a caller parked on a call is woken once when the callee's owner ends without answering (its mailbox or its
    // kernel went), and finds the failure in the slot.
    #[test]
    fn a_parked_callers_wake_runs_once_when_its_owner_ends_unanswered() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(&kernel.owners);
        let slot = Arc::new(CalledSlot::default());
        pool.calls.lock().open += 1;
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&woken);
        slot.when_ready(Box::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 0, "woken before any reply");
        drop(OwnerCall::new(Arc::clone(&slot), &pool, &kernel.program_turn()));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(slot.ready());
        assert!(super::super::scheduler::host_wait::wait_for_reply(Some(&pool), &slot).expect("outside a turn").is_err_and(|error| error.to_string().contains("owner ended")));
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
        assert!(super::super::scheduler::host_wait::wait_for_reply(None, &slot).expect("outside a turn").is_err_and(|error| error.to_string().contains("first")));
    }

    // A pending call counts its caller as waiting until it is waited out or dropped unapplied (a parked dispatch dropped).
    #[test]
    fn a_pending_call_dropped_unapplied_stops_counting_its_caller() {
        let kernel = keyed_rows();
        let _ = kernel.viewer_owner("viewer");
        let pool = Arc::clone(&kernel.owners);
        pool.calls.lock().waiting += 1;
        let pending = PendingCall { slot: Arc::new(CalledSlot::default()), pool: Arc::downgrade(&pool) };
        assert_eq!(kernel.owner_call_counts(), (0, 1));
        drop(pending);
        assert_eq!(kernel.owner_call_counts(), (0, 0));
    }

    fn until(what: &str, ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    // S9e (owner 2026-12-02): an entry on a turn that runs a step on a kernel is refused unless the turn answers its
    // holder's host ask; the answer's scope ends with it.
    #[test]
    fn an_entry_on_a_stepping_turn_is_refused_unless_it_answers_its_holders_ask() {
        let kernel = keyed_rows();
        let owner = kernel.viewer_owner("viewer").expect("a served program has session kernels");
        let turn = kernel.message_turn(owner.clone());
        assert!(turn.admit_entry().is_ok(), "control: an entry on a turn running no step was refused");
        let unit = stepping(&turn);
        assert!(turn.admit_entry().is_err(), "an entry on a stepping turn was admitted");
        assert!(!turn.nested_here());
        {
            let answering = answering_its_holders_ask(&kernel, kernel.message_turn(owner));
            let _answering_unit = stepping(&answering);
            assert!(answering.admit_entry().is_ok(), "an answering entry was refused");
            assert!(answering.nested_here());
        }
        assert!(!turn.nested_here(), "the answer's turn is the answer's alone");
        assert!(turn.admit_entry().is_err(), "the answer's end admitted an entry");
        drop(unit);
        assert!(turn.admit_entry().is_ok());
    }

    // S9 (owner 2026-12-02): a kernel is no unit of exclusion. A step in one turn leaves another turn's entry on the same
    // kernel admitted, on this thread and on another.
    #[test]
    fn a_step_in_one_turn_leaves_another_turns_entry_on_the_kernel_admitted() {
        let kernel = keyed_rows();
        let site = kernel.owner_of_site("Line", "k1");
        let stepper = kernel.message_turn(site.clone());
        let _unit = stepping(&stepper);
        assert!(stepper.admit_entry().is_err(), "control: the stepping turn's own entry was admitted");
        assert!(kernel.message_turn(site.clone()).admit_entry().is_ok(), "a step in one turn refused another turn's entry");
        let other = Arc::clone(&kernel);
        assert!(std::thread::spawn(move || {
            other.message_turn(site).admit_entry().is_ok()
        }).join().unwrap(), "a step on another thread refused an entry");
    }

    // P-058 slice 1, now by the process: a message for a process whose own message is parked stays in its mailbox, the
    // mailbox idle and no thread waiting; the process's release runs it, and a message for another process of the same
    // kernel runs meanwhile.
    #[test]
    fn a_message_for_a_held_process_waits_in_its_mailbox_and_runs_once_it_is_released() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let to = Some(pool.sessions);
        pool.procs.with_or_new(&line(""), Proc::hold_up);
        let held = SessionCallTurn { pool: Arc::clone(&pool), process: line(""), instance: None, holder: None };
        pool.mail(pool.process_of(to, &tick_message()), tick_message());
        until("the message is postponed", || idle_holding(&pool, &line(""), 1));
        drop(held);
        until("the message ran once its process was released", || idle_holding(&pool, &line(""), 0));
    }

    // G-ORBITAL-CORE-339: a session and the program follow the same hold rule. Held, each keeps a message no arm names in
    // its mailbox; released, each runs it.
    #[test]
    fn a_session_and_the_program_follow_the_same_hold_rule() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        for process in [ProcessId::Program, ProcessId::viewer("same-rule")] {
            let held = pool.hold(process.clone());
            assert!(pool.mail(process.clone(), tick_message()));
            until("the held process's message is postponed", || idle_holding(&pool, &process, 1));
            drop(held);
            until("the message ran once its process was released", || idle_holding(&pool, &process, 0));
        }
    }

    // G-ORBITAL-CORE-323: a message is no host start, so it takes no host hold of its own; a host run's message is a raw start.
    #[test]
    fn a_message_is_no_host_start_and_a_host_runs_message_is() {
        let kernel = served();
        let pool = kernel.owner_pool().id();
        let message = kernel.mailbox_turn(MailboxTurn::new(pool, None, MessageKind::Other, ProcessId::Program));
        assert!(message.hold_host_run("Driver", None).unwrap().is_none(), "a message took a host hold");
        let host_run = kernel.mailbox_turn(MailboxTurn::new(pool, None, MessageKind::HostRun, ProcessId::Program));
        let hold = host_run.hold_host_run("Driver", None).unwrap();
        assert!(hold.is_some(), "control: a host run's start took no hold");
    }

    // G-ORBITAL-CORE-339: one hold rule for every kind of process. A session whose own message is parked postpones a
    // message no arm names, as a row does; the control is the same message to a session nothing holds.
    #[test]
    fn a_message_for_a_held_session_waits_in_its_mailbox_as_a_held_rows_does() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let viewer = ProcessId::viewer("held-viewer");
        let free = ProcessId::viewer("free-viewer");
        pool.procs.with_or_new(&viewer, Proc::hold_up);
        let held = SessionCallTurn { pool: Arc::clone(&pool), process: viewer.clone(), instance: None, holder: None };
        assert!(pool.mail(viewer.clone(), tick_message()));
        assert!(pool.mail(free.clone(), tick_message()));
        until("control: the free session's message ran", || idle_holding(&pool, &free, 0));
        until("the held session's message is postponed", || idle_holding(&pool, &viewer, 1));
        drop(held);
        until("the message ran once its session was released", || idle_holding(&pool, &viewer, 0));
    }

    // G-ORBITAL-CORE-339: a dispatch of an ended session is ended by the message's viewer, whichever process it was mailed to.
    #[test]
    fn a_program_bound_dispatch_to_an_ended_session_is_ended_like_a_session_bound_one() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        for id in [ProcessId::Program, ProcessId::viewer("gone")] {
            let (reply, waiting) = pool.viewer_dispatches_reply_to();
            let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, |_| unreachable!("an ended session's dispatch never starts"));
            let dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start);
            let thread = super::super::viewer_dispatch::ViewerThread { context: Arc::default() };
            let message = super::super::viewer_dispatch::ViewerMessage { dispatch, thread, viewer: "gone".to_string(), reply };
            pool.end_unrun(None, &id, OwnerMessage::Dispatch(Box::new(message)), Unrun::SessionEnded);
            assert!(matches!(waiting.wait(), Err(crate::resumable::DispatchError::Kernel(super::super::KernelError::SessionEnded { session })) if session == "gone"), "{id:?}");
        }
    }

    struct ReentersOnDrop {
        kernel: Arc<RuntimeKernel>,
        entered: std::sync::mpsc::Sender<usize>,
    }

    impl Drop for ReentersOnDrop {
        fn drop(&mut self) {
            let waiting = self.kernel.waiting_messages();
            let _ = self.entered.send(waiting);
        }
    }

    /// Mail `id`'s held mailbox a dispatch whose drop reads the process table; its waiter and what the drop reports.
    fn reentering_dispatch(kernel: &Arc<RuntimeKernel>, id: &ProcessId) -> (super::super::viewer_dispatch::ViewerReply, std::sync::mpsc::Receiver<usize>) {
        let pool = kernel.owner_pool();
        let (entered, dropped) = std::sync::mpsc::channel();
        let probe = ReentersOnDrop { kernel: Arc::clone(kernel), entered };
        let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, move |_| {
            let _probe = probe;
            unreachable!("a held mailbox runs nothing")
        });
        let (reply, waiting) = pool.viewer_dispatches_reply_to();
        let dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start);
        let thread = super::super::viewer_dispatch::ViewerThread { context: Arc::default() };
        let message = super::super::viewer_dispatch::ViewerMessage { dispatch, thread, viewer: "ana".to_string(), reply };
        held_mailbox(pool, id);
        assert!(pool.mail(id.clone(), OwnerMessage::Dispatch(Box::new(message))));
        (waiting, dropped)
    }

    #[test]
    fn a_withdrawn_dispatchs_drop_can_reenter_the_process_table() {
        let kernel = keyed_rows();
        let (waiting, dropped) = reentering_dispatch(&kernel, &line("k1"));
        let pool = Arc::clone(kernel.owner_pool());
        std::thread::spawn(move || pool.withdraw(&waiting));
        assert_eq!(dropped.recv_timeout(std::time::Duration::from_secs(5)), Ok(0));
        empty_mailbox(kernel.owner_pool(), &line("k1"));
    }

    #[test]
    fn control_withdrawing_another_reply_leaves_the_dispatch_queued() {
        let kernel = keyed_rows();
        let (waiting, dropped) = reentering_dispatch(&kernel, &line("k1"));
        let pool = kernel.owner_pool();
        let (_reply, other) = pool.viewer_dispatches_reply_to();
        pool.withdraw(&other);
        assert_eq!((queue_len(pool, &line("k1")), dropped.try_recv()), (1, Err(std::sync::mpsc::TryRecvError::Empty)));
        pool.withdraw(&waiting);
        empty_mailbox(pool, &line("k1"));
    }

    /// Mail `id`'s held mailbox a delivery holding a lineage ticket; the lineage and what its settling reads off the table.
    fn ticketed_delivery(kernel: &Arc<RuntimeKernel>, id: &ProcessId) -> (Arc<super::super::mount_barrier::MountLineage>, std::sync::mpsc::Receiver<usize>) {
        let pool = kernel.owner_pool();
        let lineage = Arc::new(super::super::mount_barrier::MountLineage::default());
        let mut sent = SentUnit::resting_at("Line", "k1");
        sent.ticket = Some(lineage.ticket());
        let (settled, seen) = std::sync::mpsc::channel();
        let reading = Arc::clone(kernel);
        lineage.when_settled(Box::new(move || {
            let _ = settled.send(reading.waiting_messages());
        }));
        held_mailbox(pool, id);
        assert!(pool.mail(id.clone(), OwnerMessage::Deliver(Box::new(sent))));
        (lineage, seen)
    }

    #[test]
    fn a_taken_events_ticket_drop_can_reenter_the_process_table() {
        let kernel = keyed_rows();
        let (_lineage, settled) = ticketed_delivery(&kernel, &line("k1"));
        let pool = Arc::clone(kernel.owner_pool());
        let (taken, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || taken.send(pool.take_event(&line("k1"), &[]).map(|(event, _)| event)));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some("WORK".to_string())));
        assert_eq!(settled.try_recv(), Ok(0));
        empty_mailbox(kernel.owner_pool(), &line("k1"));
    }

    #[test]
    fn control_an_excepted_event_stays_with_its_ticket() {
        let kernel = keyed_rows();
        let (lineage, _settled) = ticketed_delivery(&kernel, &line("k1"));
        let pool = kernel.owner_pool();
        assert_eq!(pool.take_event(&line("k1"), &["WORK".to_string()]), None);
        assert_eq!((queue_len(pool, &line("k1")), lineage.open_tickets()), (1, 1));
        assert!(pool.take_event(&line("k1"), &[]).is_some());
        empty_mailbox(pool, &line("k1"));
    }

    // G-ORBITAL-CORE-339: a store call's parked turn holds its own process, as every kind does, until it is given back.
    #[test]
    fn a_store_calls_parked_turn_holds_its_own_process_until_it_is_given_back() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let call = ProcessId::store_call("frame-x");
        let on = kernel.message_turn(call.clone());
        let held = on.hold_parked_owner(None).expect("a store call's parked turn holds");
        assert!(pool.procs.with(&call, |proc| proc.held == 1).unwrap_or(false));
        let mut borrowed = false;
        pool.procs.each(|id, _| borrowed |= matches!(id, ProcessId::Session(_)));
        assert!(!borrowed, "the store call borrowed no session's process");
        drop(held);
        assert!(!pool.procs.has(&call), "the store call is retired once nothing follows it");
    }

    fn row_elsewhere(kernel: &Arc<RuntimeKernel>, place: Option<usize>) -> String {
        (0..512).map(|i| format!("r{i}")).find(|row| kernel.place_of_site("Line", row) != place).expect("a row at another place")
    }

    fn sibling_of(kernel: &Arc<RuntimeKernel>, place: Option<usize>, own: &str) -> String {
        (0..512).map(|i| format!("r{i}")).find(|row| row != own && kernel.place_of_site("Line", row) == place).expect("a sibling row at the same place")
    }

    // P-058 L4: the rest a message leaves is its own turn's, never the thread's: a second message on the same thread reads none
    // of it.
    #[test]
    fn a_messages_rest_is_its_turns_not_its_threads() {
        let kernel = keyed_rows();
        let first = kernel.message_turn(ProcessId::Program);
        first.note_rest(7, false);
        let second = kernel.message_turn(ProcessId::Program);
        assert_eq!(second.rest(), (None, false), "another message on this thread reads none of it");
        assert_eq!(first.rest(), (Some(7), false), "control: the message that noted it reads it back");
        first.note_store_call_parked();
        assert_eq!(first.rest(), (Some(7), true), "control: a store call's park keeps the rest it noted");
    }

    // L1: a hold a drive hands to its runner's park rides the continuation, so a park its runner never made gives it back
    // with the continuation, on whichever thread drops it; a session kernel's turn with no session holds nothing.
    #[test]
    fn an_unclaimed_parked_hold_is_given_back() {
        let kernel = served();
        assert!(kernel.start_owners(), "a served program has owners");
        let mut continuation = kernel.program_turn().idle_continuation();
        continuation.held = kernel.program_turn().hold_parked_owner(None).map(Box::new);
        assert_eq!(kernel.owner_hold_count(), 1, "the program's turn is held");
        let elsewhere = std::thread::spawn(move || drop(continuation));
        elsewhere.join().expect("the other thread dropped the continuation");
        assert_eq!(kernel.owner_hold_count(), 0, "the hold went with the continuation, not the thread");
        let viewer = (0..64).map(|i| format!("v{i}")).find(|viewer| kernel.place_of_viewer(viewer) == Some(0)).expect("a viewer placed at session place 0");
        assert!(kernel.message_turn(ProcessId::viewer(&viewer)).hold_parked_owner(None).is_none());
    }

    /// A program whose session trait `Beat` reads the store-bound `Ticket` t1 on its `pulse` tick; the `Rows` driver
    /// answers only once its keyed `os/wait` completes.
    fn tick_store_program() -> serde_json::Value {
        json!({ "name": "tick-parks", "typeContractVersion": 1, "orbitals": [
            { "name": "Tickets",
              "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
                  "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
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
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let native = Arc::new(crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let asked: Arc<orbital_core_base::sync::Mutex<Vec<(String, crate::resumable::CallSite)>>> = Arc::default();
        let recorded = Arc::clone(&asked);
        let sink = Arc::new(crate::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            crate::os_host::completion::answers(move |ask: &_, request: &crate::resumable::IoRequest| match request {
                crate::resumable::IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                    recorded.lock().push((key.clone(), site.clone()));
                    crate::resumable::IoAnswer::ServiceDeferred
                }
                other => native.answer(ask, other),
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
        let turn = kernel.host_turn(Some(session));
        turn.step_entity_view("Beat", crate::process_result::RUNTIME_SINGLETON).get_path("n").as_deref().and_then(Value::as_number)
    }

    /// `session`'s `Beat` asked, then its `pulse` sent to its session kernel as a tick message, parked on its store call.
    fn tick_parked(served: &Deferring, session: &str) -> usize {
        {
            let turn = served.kernel.host_turn(Some(session));
            turn.dispatch("Beat", None, "ASK", Value::Null).unwrap();
        }
        let parks = park_row(&served.kernel, "parksOnStoreCalls");
        let singleton = crate::process_result::RUNTIME_SINGLETON.to_string();
        assert!(served.kernel.program_turn().send_tick_rows("Beat", "pulse", Some(Arc::from(session)), vec![(singleton.clone(), singleton)], false).is_empty(), "the session's kernel, not the program's, owns its tick");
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
        complete_asks_until(&served, "the abandoned tick's call ended", || served.kernel.parked_call_count() == 0 && served.kernel.store_call_mailbox_count() == 0 && !served.kernel.owner_work_in_flight());
        assert!(served.kernel.session_ended("bo"));
        assert_eq!(served.kernel.owner_hold_count(), 0);
    }

    fn store_call_continues(schedule: &super::super::schedule::Schedule) -> usize {
        schedule.passed().iter().filter(|point| point.contains(":store-call:") && point.contains(":continue:")).count()
    }

    // M2 (EXEC-DIST-9): one refusal path for every message kind. A store call's message of a session that ended is
    // dropped unrun, as any other message of an ended session is; it is never stepped.
    #[test]
    fn a_frame_message_of_an_ended_session_is_never_stepped() {
        let served = deferring(tick_store_program());
        let schedule = super::super::schedule::Schedule::new();
        schedule.run_free();
        served.kernel.follow_schedule(schedule.clone(), "program");
        tick_parked(&served, "bo");
        served.kernel.free_session("bo");
        complete_asks_until(&served, "the ended session's call ended", || served.kernel.parked_call_count() == 0 && served.kernel.store_call_mailbox_count() == 0 && !served.kernel.owner_work_in_flight());
        assert_eq!(store_call_continues(&schedule), 0, "a frame stepped a message of an ended session: {:?}", schedule.passed());
    }

    // Control: the same tick of a live session is stepped to its end.
    #[test]
    fn control_a_frame_message_of_a_live_session_is_stepped() {
        let served = deferring(tick_store_program());
        let schedule = super::super::schedule::Schedule::new();
        schedule.run_free();
        served.kernel.follow_schedule(schedule.clone(), "program");
        tick_parked(&served, "ana");
        complete_asks_until(&served, "the live session's tick ended", || beat_n(&served.kernel, "ana") == Some(1.0) && !served.kernel.owner_work_in_flight());
    }

    type Envelope = Arc<crate::kernel::viewer_dispatch::RunContext>;

    /// `id`'s mailbox as a scheduler running one of its messages holds it: what is sent to it queues and nothing runs it.
    fn held_mailbox(pool: &OwnerPool, id: &ProcessId) {
        pool.procs.with_or_new(id, |proc| proc.queued = true);
    }

    /// The contexts the messages queued in `id`'s mailbox were born with, in arrival order.
    fn queued_contexts(pool: &OwnerPool, id: &ProcessId) -> Vec<Envelope> {
        pool.procs
            .with(id, |proc| {
                proc.queue
                    .iter()
                    .filter_map(|message| match message {
                        OwnerMessage::Tick { context, .. } | OwnerMessage::DueTick { context, .. } | OwnerMessage::EndSession { context, .. } | OwnerMessage::HostRun { context, .. } => Some(Arc::clone(context)),
                        OwnerMessage::Completion(completion) => Some(Arc::clone(&completion.context)),
                        OwnerMessage::Pass(pass) => Some(Arc::clone(&pass.context)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// What a context names to the turn that runs it: session, asker, stamp and locale.
    fn named_by(context: &Envelope) -> (Option<String>, Option<String>, f64, Option<String>) {
        (context.session().map(str::to_string), context.asker().map(|asker| asker.to_string()), context.now(), context.locale().cloned())
    }

    /// A program turn of `kernel` at the instant `now`.
    fn at(kernel: &RuntimeKernel, now: f64) -> crate::kernel::Turn<'_> {
        let turn = kernel.program_turn();
        *turn.scratch().dispatch_now.write() = Some(now);
        turn
    }

    // A tick sent to a session's scheduler is born with the session that armed its rows and the sender's stamp and locale.
    #[test]
    fn a_session_tick_message_carries_the_rows_session_and_the_senders_stamp_and_locale() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let ana = ProcessId::viewer("ana");
        held_mailbox(&pool, &ana);
        let rows = || vec![("k1".to_string(), "k1".to_string())];
        let (turn, other) = (at(&kernel, 5.0), at(&kernel, 6.0));
        let _locale = turn.enter_locale(Some("ar")).expect("a program declaring no locales accepts any");
        let _other_locale = other.enter_locale(Some("en")).expect("a program declaring no locales accepts any");
        assert!(turn.send_tick_rows("Line", "t", Some(Arc::from("ana")), rows(), false).is_empty());
        assert!(other.send_tick_rows("Line", "t", Some(Arc::from("ana")), rows(), false).is_empty());
        let sent: Vec<_> = queued_contexts(&pool, &ana).iter().map(named_by).collect();
        assert_eq!(sent, [(Some("ana".to_string()), None, 5.0, Some("ar".to_string())), (Some("ana".to_string()), None, 6.0, Some("en".to_string()))], "each tick carries its own sender's stamp and locale");
        empty_mailbox(&pool, &ana);
    }

    // Control: a program-wide row's tick carries no session, and the asker of the program-session step that sent it.
    #[test]
    fn control_a_program_wide_ticks_message_carries_the_senders_asker_and_no_session() {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        held_mailbox(&pool, &row);
        let rows = || vec![("k1".to_string(), "k1".to_string())];
        let (turn, other) = (at(&kernel, 5.0), at(&kernel, 5.0));
        let _asker = turn.enter_asker(Some(Arc::from("bo")));
        let _other_asker = other.enter_asker(Some(Arc::from("cy")));
        assert!(turn.send_tick_rows("Line", "t", None, rows(), false).is_empty());
        assert!(other.send_tick_rows("Line", "t", None, rows(), false).is_empty());
        let sent: Vec<_> = queued_contexts(&pool, &row).iter().map(named_by).collect();
        assert_eq!(sent, [(None, Some("bo".to_string()), 5.0, None), (None, Some("cy".to_string()), 5.0, None)]);
        empty_mailbox(&pool, &row);
    }

    // A due tick is born where the timer crossed into the kernel: the program session, no asker, and no instant (its run
    // reads the clock inside its own turn).
    #[test]
    fn a_due_tick_message_is_born_in_the_program_session_with_no_instant_of_its_own() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        held_mailbox(&pool, &ProcessId::Program);
        assert_eq!(kernel.send_due_tick("Driver", "t"), DueTickSent::Sent);
        let sent = queued_contexts(&pool, &ProcessId::Program);
        assert_eq!(sent.len(), 1);
        let (session, asker, now, locale) = named_by(&sent[0]);
        assert_eq!((session, asker, locale), (None, None, None));
        assert_eq!(now, 0.0, "a due tick carries no instant: its run reads the clock");
        empty_mailbox(&pool, &ProcessId::Program);
    }

    // A session's end is born with the session it ends and no instant; another session's end names its own.
    #[test]
    fn a_session_end_message_carries_the_session_it_ends_and_no_instant() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let (ana, bo) = (ProcessId::viewer("ana"), ProcessId::viewer("bo"));
        held_mailbox(&pool, &ana);
        held_mailbox(&pool, &bo);
        assert!(kernel.send_end_session("ana"));
        assert!(kernel.send_end_session("bo"));
        for (process, session) in [(&ana, "ana"), (&bo, "bo")] {
            let sent = queued_contexts(&pool, process);
            assert_eq!(sent.len(), 1, "{session}");
            let (named, asker, now, locale) = named_by(&sent[0]);
            assert_eq!((named.as_deref(), asker, locale), (Some(session), None, None));
            assert_eq!(now, 0.0, "{session}: a boundary names no instant");
        }
        empty_mailbox(&pool, &ana);
        empty_mailbox(&pool, &bo);
    }

    // A host's raw run is born in the session it is posted for; the program's names none.
    #[test]
    fn a_host_run_message_carries_the_session_it_was_posted_for_and_no_instant() {
        let kernel = served();
        let pool = Arc::clone(kernel.owner_pool());
        let ana = ProcessId::viewer("ana");
        held_mailbox(&pool, &ana);
        held_mailbox(&pool, &ProcessId::Program);
        kernel.post_host_run(Some("ana"), false, Box::new(|_| {}));
        kernel.post_host_run(None, false, Box::new(|_| {}));
        for (process, session) in [(&ana, Some("ana")), (&ProcessId::Program, None)] {
            let sent = queued_contexts(&pool, process);
            assert_eq!(sent.len(), 1, "{session:?}");
            let (named, asker, now, locale) = named_by(&sent[0]);
            assert_eq!((named.as_deref(), asker, locale), (session, None, None));
            assert_eq!(now, 0.0, "{session:?}: a boundary names no instant");
        }
        empty_mailbox(&pool, &ana);
        empty_mailbox(&pool, &ProcessId::Program);
    }

    // A host's answer is born where it crossed into the kernel: the session its key names, with no instant.
    #[test]
    fn a_completion_message_carries_the_session_its_key_names_and_no_instant() {
        use crate::os_host::completion::OsCompletionSink;
        let served = deferring(tick_store_program());
        let pool = Arc::clone(served.kernel.owner_pool());
        held_mailbox(&pool, &ProcessId::Program);
        held_mailbox(&pool, &ProcessId::viewer("ana"));
        let site = crate::resumable::CallSite { orbital: None, trait_name: "Beat".into(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.into(), emit: Default::default() };
        for session in [Some("ana"), None] {
            let key = crate::resumable::host_call_key(session, "Beat", "", "k");
            let call = crate::resumable::IoRequest::CallService { service: "s".into(), method: "m".into(), args: Value::Null, key: Some(key.clone()), caller: None, site: Some(site.clone()) };
            let _ = served.sink.begin_dispatch().answer(&|_: &crate::resumable::IoRequest| crate::resumable::IoAnswer::ServiceDeferred, &call);
            served.sink.complete(&site, &key, Ok(Value::Null));
        }
        let mut sent = queued_contexts(&pool, &ProcessId::viewer("ana"));
        sent.extend(queued_contexts(&pool, &ProcessId::Program));
        assert_eq!(sent.len(), 2);
        for (context, session) in sent.iter().zip([Some("ana"), None]) {
            let (named, asker, now, locale) = named_by(context);
            assert_eq!((named.as_deref(), asker, locale), (session, None, None));
            assert_eq!(now, 0.0, "{session:?}: a boundary names no instant");
        }
        empty_mailbox(&pool, &ProcessId::Program);
        empty_mailbox(&pool, &ProcessId::viewer("ana"));
    }

    /// Row `k1` waits on a host ask that the thread answering it sends work for; `posted` puts that work's rest in the
    /// row's mailbox as the message `admitted` for an ask would.
    fn rest_beside_an_asking_turn(admitted: bool, park: bool) -> Option<usize> {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let row = line("k1");
        let ask = super::process_drive::AskId::mint();
        pool.procs.with_or_new(&row, |proc| {
            proc.queued = true;
            proc.asking = 1;
            proc.answering.push(ask);
        });
        let mut mailbox = MailboxTurn::new(pool.id(), pool.place_of(&row), MessageKind::Other, row.clone());
        Arc::get_mut(&mut mailbox).expect("unshared").for_ask = admitted.then_some(ask);
        let message = kernel.mailbox_turn(mailbox);
        let rest = parked_turn(kernel.program_turn().idle_continuation());
        if park {
            let ask = crate::resumable::StoreAsk { driver: "Rows".into(), key: "store-child".into(), request: crate::resumable::IoRequest::ListRows { entity_type: "Ask".into(), collection: "Ask".into(), limit: None }, ensure: None };
            let call = kernel.store_calls.own(&ask);
            let mut child = kernel.program_turn().idle_continuation();
            child.store = Some(Box::new(crate::resumable::StoreLeg { ask, driver: None, call: call.clone(), seed: None, round: None }));
            let mut rest = rest;
            rest.continuation.children.push_back(child);
            kernel.park_turn(&message, rest);
            assert_eq!(kernel.parked_call_count(), 1, "the turn did not park");
            call.give_up();
        } else {
            kernel.continue_owner_turn(&message, rest);
        }
        let at = pool.procs.with(&row, |proc| {
            assert_eq!(proc.queue.len(), 1, "the rest is not in its mailbox");
            let at = pool.runnable_at(proc, None, None);
            while proc.take(0).is_some() {}
            proc.asking = 0;
            proc.queued = false;
            at
        });
        at.flatten()
    }

    #[test]
    fn a_dispatch_admitted_for_an_ask_that_then_parks_is_resumed_beside_the_asking_turn() {
        assert_eq!(rest_beside_an_asking_turn(true, true), Some(0));
    }

    #[test]
    fn a_dispatch_admitted_for_an_ask_that_yields_at_the_unit_bound_keeps_its_admission() {
        assert_eq!(rest_beside_an_asking_turn(true, false), Some(0));
    }

    #[test]
    fn control_the_rest_of_a_message_no_ask_waits_on_stays_behind_the_asking_turn() {
        assert_eq!(rest_beside_an_asking_turn(false, false), None);
        assert_eq!(rest_beside_an_asking_turn(false, true), None);
    }

    /// Says the completion waits, once running `meanwhile` while no process lock is held.
    struct Waits {
        waits: std::sync::atomic::AtomicBool,
        meanwhile: orbital_core_base::sync::Mutex<Option<Box<dyn FnOnce(&Waits) + Send>>>,
        ran: std::sync::atomic::AtomicBool,
    }

    impl OwnerRunner for Waits {
        fn threads(&self) -> bool {
            true
        }
        fn scope(&self, _: crate::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn crate::kernel::process_drive::AskScope> {
            unreachable!("no dispatch runs")
        }
        fn report(&self, _: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {}
        fn run_completion(&self, _: &RuntimeKernel, _: &crate::kernel::Turn<'_>, _: OwnerCompletion, _: bool) {
            self.ran.store(true, Ordering::SeqCst);
        }
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            let waited = self.waits.load(Ordering::SeqCst);
            if let Some(meanwhile) = self.meanwhile.lock().take() {
                meanwhile(self);
            }
            waited
        }
    }

    /// Drain the program's mailbox holding one completion, releasing it between the host's answer and the decision when
    /// `released`; answers whether it ran.
    fn completion_drained(released: bool) -> bool {
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = served();
            let pool = Arc::clone(kernel.owner_pool());
            let wake = Arc::clone(&pool);
            let runner = Arc::new(Waits {
                waits: true.into(),
                meanwhile: orbital_core_base::sync::Mutex::new(released.then(|| {
                    Box::new(move |runner: &Waits| {
                        runner.waits.store(false, Ordering::SeqCst);
                        wake.wake();
                    }) as Box<dyn FnOnce(&Waits) + Send>
                })),
                ran: false.into(),
            });
            let serving: Arc<dyn OwnerRunner> = Arc::clone(&runner) as _;
            kernel.serve_owners(Arc::downgrade(&serving));
            pool.procs.with_or_new(&ProcessId::Program, |proc| {
                proc.queued = true;
                proc.put(booked_completion(ProcessId::Program, None), Deposit::PastBound);
            });
            // As a scheduler runs it: again while the turn says more can run.
            if matches!(pool.drain_turn(&ProcessId::Program, 1), TurnEnd::More) {
                pool.drain_turn(&ProcessId::Program, 1);
            }
            done.send(runner.ran.load(Ordering::SeqCst)).expect("the test listens");
        });
        answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the drain ends")
    }

    #[test]
    fn a_wake_between_the_off_lock_read_and_the_idle_decision_is_not_lost() {
        assert!(completion_drained(true));
    }

    #[test]
    fn control_a_completion_that_still_waits_stays_in_its_mailbox() {
        assert!(!completion_drained(false));
    }

    /// Post a continuation for `session` once `ana` has been freed; answers how it landed.
    fn answer_for(session: &str) -> Result<(), bool> {
        let kernel = served_here();
        kernel.free_session("ana");
        kernel.settle_host_work();
        assert!(kernel.session_ended("ana"), "ana's end did not run");
        let (done, answered) = std::sync::mpsc::channel();
        let reply = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
        reply.then_posted(Arc::clone(&kernel), Some(session.to_string()), Box::new(move |landed| {
            done.send(match landed {
                Ok(_) => Ok(()),
                Err(down) => Err(matches!(down, super::super::call::Down::Ended(_))),
            })
            .expect("the test listens");
        }));
        answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the continuation is answered")
    }

    type Ran = Arc<std::sync::Mutex<Vec<&'static str>>>;

    fn replaying(recording: &[&str]) -> (Arc<RuntimeKernel>, Arc<super::super::schedule::Schedule>, Ran) {
        use super::super::schedule::{RecordedEntry, RecordedMessage, Schedule};
        let kernel = served_here();
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(schedule.clone(), "program");
        let entries: Vec<_> = recording.iter().map(|session| RecordedEntry::of(ProcessId::viewer(session).spelled(), RecordedMessage::HostRun)).collect();
        schedule.allow_recorded("program", &entries);
        (kernel, schedule, Ran::default())
    }

    fn host_run(kernel: &RuntimeKernel, ran: &Ran, session: &str, what: &'static str) {
        let ran = Arc::clone(ran);
        kernel.post_host_run(Some(session), false, Box::new(move |_| ran.lock().unwrap().push(what)));
    }

    #[test]
    fn a_replay_does_not_spend_an_entry_on_an_unrecorded_turn() {
        let (kernel, schedule, ran) = replaying(&["p", "p", "q"]);
        host_run(&kernel, &ran, "q", "q");
        host_run(&kernel, &ran, "p", "p1");
        let answered = Arc::clone(&ran);
        let reply = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
        reply.then_posted(Arc::clone(&kernel), Some("p".to_string()), Box::new(move |_| answered.lock().unwrap().push("p-answer")));
        assert_eq!(*ran.lock().unwrap(), ["p-answer", "p1"], "q ran before p's second entry");
        host_run(&kernel, &ran, "p", "p2");
        kernel.settle_host_work();
        assert_eq!(*ran.lock().unwrap(), ["p-answer", "p1", "p2", "q"]);
        assert_eq!(schedule.recorded().len(), 3);
    }

    #[test]
    fn control_a_recorded_turn_still_pops_the_recording() {
        let (kernel, schedule, ran) = replaying(&["p", "q"]);
        host_run(&kernel, &ran, "q", "q");
        host_run(&kernel, &ran, "p", "p");
        kernel.settle_host_work();
        assert_eq!(*ran.lock().unwrap(), ["p", "q"]);
        assert_eq!(schedule.expected_front(), None);
    }

    #[test]
    fn an_answer_for_an_ended_session_is_ended_unrun() {
        assert_eq!(answer_for("ana"), Err(true));
    }

    #[test]
    fn control_an_answer_for_a_live_session_runs() {
        assert_eq!(answer_for("bo"), Ok(()));
    }
}

impl crate::kernel::Turn<'_> {
    /// This kernel when [`Self::serve_here`] serves it and a host's entry may be sent to its mailbox.
    pub(super) fn here_program(&self) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index().is_some() {
            return None;
        }
        let runner = self.kernel().owner_runner.read().clone()?;
        let here: Arc<dyn OwnerRunner> = self.kernel().here_runner.get()?;
        if !std::sync::Weak::ptr_eq(&runner, &Arc::downgrade(&here)) {
            return None;
        }
        self.kernel().self_ref.read().clone()?.upgrade()
    }

    /// This kernel when a host's own threads serve its owners ([`Self::serve_owners`]) and a host's entry may be sent to
    /// its Program mailbox, the reply waited on.
    pub(super) fn host_served_program(&self) -> Option<Arc<RuntimeKernel>> {
        if self.owner_index().is_some() || self.kernel().owner_runner.read().is_none() {
            return None;
        }
        self.kernel().self_ref.read().clone()?.upgrade()
    }

    /// The owner of `trait_name`'s state on `row` as stepped by a unit `in_session` (a viewer's session, not the program
    /// session): a program-wide row's scheduler, the session's scheduler for a trait with one instance per session while
    /// the unit steps in a session, else the program's kernel (`None`).
    fn owner_of(&self, pool: &OwnerPool, trait_name: &str, row: Option<&str>, session: Option<&str>) -> ProcessId {
        if let Some(row) = row.filter(|row| *row != crate::process_result::RUNTIME_SINGLETON && self.kernel().scheduled_rows(trait_name)) {
            return pool.row_id(trait_name, row);
        }
        match session {
            Some(session) if self.kernel().owner_class(trait_name) == OwnerClass::Session && self.owner_index().is_some() => ProcessId::viewer(session),
            _ => ProcessId::Program,
        }
    }

    /// Send `unit` to owner `to` (a row kernel, or the program's kernel for `None`); its reply lands in the pending call.
    /// A caller that waits on it in place keeps its thread meanwhile (owner 2026-11-30 night): the callee never calls, so it
    /// never needs that thread. A parked caller gives its thread up (P5-4).
    pub(super) fn send_call(&self, pool: &Arc<OwnerPool>, to: ProcessId, unit: super::dispatch_run::CalledUnit) -> PendingCall {
        let what = format!("{}:{}", unit.trait_name(), unit.event());
        let landing = self.call_landing(|| what.clone());
        let slot = Arc::new(CalledSlot::new(what, landing).tokened(unit.token()));
        pool.calls.lock().open += 1;
        let call = OwnerCall::new(Arc::clone(&slot), pool, self);
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %unit.trait_name(), event = %unit.event(), to = %to.spelled(), from = ?self.owner_index(), "owner:call");
        // Judged and put under one lock, as a dispatch is.
        match pool.deposit(&to, OwnerMessage::Call(Box::new(unit), call), Deposit::Bounded) {
            Ok(true) => pool.start(to),
            Ok(false) => {}
            Err((message, why)) => pool.turn_away(&to, message, why),
        }
        pool.calls.lock().waiting += 1;
        PendingCall { slot, pool: Arc::downgrade(pool) }
    }

    /// Whether a unit of a dispatch driven here that must call another owner parks instead of waiting (P5-4): the drive
    /// may park ([`Self::parks_here`]).
    pub(crate) fn calls_park_here(&self) -> bool {
        self.parks_here()
    }


    /// The scheduler place of the process this turn acts as; `None` for the program's, or for none.
    pub(crate) fn owner_index(&self) -> Option<usize> {
        match self.acting()? {
            ProcessId::Program => None,
            process => self.kernel().owners.place_of(&process),
        }
    }
}

impl RuntimeKernel {
    /// The scheduler place `trait_name`'s row `row` steps at; `None` for the program's own.
    pub fn place_of_site(&self, trait_name: &str, row: &str) -> Option<usize> {
        let owner = self.owner_of_site(trait_name, row);
        self.owners.place_of(&owner)
    }

    /// The scheduler place a viewer's session steps at, once a host serves the program's owners.
    pub fn place_of_viewer(&self, viewer: &str) -> Option<usize> {
        let owner = self.viewer_owner(viewer)?;
        self.owners.place_of(&owner)
    }

    /// The scheduler place a store call steps at, once a host serves the program's owners.
    pub fn place_of_store_call(&self, frame: &str) -> Option<usize> {
        self.owner_pool().place_of(&ProcessId::store_call(frame))
    }

    /// Whether a host's raw run for `session`'s process (the program's for `None`) must wait: a host run holds the process,
    /// or earlier host work waits in its mailbox (EXEC-CONC-2).
    pub fn host_run_waits(&self, session: Option<&str>) -> bool {
        self.owner_pool().procs.with(&host_process(session), |proc| proc.host_start_waits()).unwrap_or(false)
    }

    /// Post `work`, a host's raw run for `session`'s process, to its mailbox: it runs once no host run holds the process,
    /// a resume ahead of the starts waiting there (EXEC-CONC-2).
    pub fn post_host_run(&self, session: Option<&str>, resume: bool, work: HostWork) {
        let kind = if resume { MessageKind::Resume } else { MessageKind::HostRun };
        self.post_host_message(host_process(session), resume, kind, work);
    }

    /// [`Self::post_host_run`] for any process: a row's and a store call's runs carry the program session's context.
    pub(crate) fn post_process_run(&self, process: ProcessId, work: HostWork) {
        self.post_host_message(process, false, MessageKind::HostRun, work);
    }

    fn post_host_message(&self, process: ProcessId, resume: bool, kind: MessageKind, work: HostWork) {
        let pool = self.owner_pool();
        let session = match &process {
            ProcessId::Session(viewer) => Some(Arc::clone(viewer)),
            _ => None,
        };
        let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(session));
        match pool.deposit(&process, OwnerMessage::HostRun { work, context, kind, origin: Origin::root() }, if resume { Deposit::Front } else { Deposit::PastBound }) {
            Ok(true) => pool.start(process),
            Ok(false) => {}
            Err((message, why)) => pool.turn_away(&process, message, why),
        }
    }

    /// Post `answer` to `session`'s process. With no runner left to run it, it is dropped here, which answers it ended.
    pub(crate) fn post_answer(&self, session: Option<&str>, mut answer: super::viewer_dispatch::AnswerContinuation) {
        let pool = self.owner_pool();
        if pool.runner().is_none() {
            return drop(answer);
        }
        if let Some(asker) = answer.for_ask.and_then(|ask| pool.asker_origin(ask)) {
            answer.origin.join(&asker);
        }
        let process = host_process(session);
        let context = Arc::new(super::viewer_dispatch::RunContext::at_boundary(session.map(Arc::from)));
        match pool.deposit(&process, OwnerMessage::Answer { answer: Box::new(answer), context }, Deposit::Front) {
            Ok(true) => pool.start(process),
            Ok(false) => {}
            Err((message, why)) => pool.turn_away(&process, message, why),
        }
    }

    /// The one step a host's start takes into `session`'s process: when it holds a dispatch or a host run waits in its
    /// mailbox, the work `prepare` builds is posted behind them and `Ok(true)` answers; when it is free nothing is built
    /// and `Ok(false)` answers, the host starts the request itself as a message of the mailbox. A refusal of `prepare`
    /// posts nothing.
    pub fn host_run_or_post<E>(&self, session: Option<&str>, prepare: impl FnOnce() -> Result<HostWork, E>) -> Result<HostSlot, E> {
        let pool = self.owner_pool();
        let process = host_process(session);
        {
            let free = pool.procs.with_or_new(&process, |proc| {
                let free = !proc.host_start_waits();
                if free {
                    proc.starting += 1;
                }
                free
            });
            if free {
                return Ok(HostSlot::Free(StartClaim { pool: Arc::clone(pool), process }));
            }
        }
        let work = prepare()?;
        self.post_host_message(process, false, MessageKind::QueuedStart, work);
        Ok(HostSlot::Posted)
    }

    /// Run the host work that is runnable now on this thread, when no scheduler thread serves this kernel's mailboxes.
    pub fn settle_host_work(&self) {
        let pool = self.owner_pool();
        if !pool.threads() {
            let _ = pool.with_here_queue(|queue| queue.settle());
        }
    }

}


#[cfg(test)]
mod due_tick_wake_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // G-ORBITAL-CORE-366: a deadline row due while its tick's firing is open names no wake, or the kernel's clock re-arms
    // at 0 ms and spins until that firing ends; it names the wake again once the firing ends.
    #[test]
    fn a_due_row_of_a_tick_whose_firing_is_open_names_no_wake_until_that_firing_ends() {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
        let now = Arc::clone(&clock);
        let kernel = RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..crate::config::KernelConfig::default() },
        );
        let program = serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [{ "name": "Timer", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }], "transitions": [
                    { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] }
                ] },
                "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        kernel.host_turn(None).dispatch("Timer", None, "ARM", Value::Null).unwrap();
        clock.store(1_800_000_000_900, Ordering::SeqCst);
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: a due row names the wake");
        let tick = ("Timer".to_string(), "fire".to_string());
        kernel.owners.due_ticks.book.lock().open.insert(tick.clone(), 1);
        assert_eq!(kernel.next_deadline_ms(), None, "its firing is open: the row names no wake");
        assert!(matches!(kernel.owners.due_ticks.ended(Some(Firing { tick, resumed: None, part: false }), None), FiringStep::Done), "the firing's last chain ended");
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "once the firing ends the row names the wake again");
    }
}

#[cfg(test)]
mod held_tick_wake_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn armed() -> Arc<RuntimeKernel> {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_900));
        let kernel = RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig { clock: Some(Arc::new(move || clock.load(Ordering::SeqCst) as f64)), ..crate::config::KernelConfig::default() },
        );
        let program = serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [{ "name": "Timer", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }], "transitions": [
                    { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", -400, "ms"]]] }
                ] },
                "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        kernel.host_turn(None).dispatch("Timer", None, "ARM", Value::Null).unwrap();
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: a due row names the wake");
        kernel
    }

    // G-ORBITAL-SHELL-RUST-088: a tick handed to another kernel to run is handed once until its firing ends, and names no
    // wake meanwhile.
    #[test]
    fn a_tick_handed_out_is_handed_once_until_it_is_handed_back() {
        let kernel = armed();
        assert!(kernel.hand_tick_out("Timer", "fire"));
        assert!(!kernel.hand_tick_out("Timer", "fire"), "a tick whose handed firing is open was handed again");
        assert_eq!(kernel.next_deadline_ms(), None, "a handed tick's due row named a wake");
        kernel.tick_handed_back("Timer", "fire");
        assert!(kernel.hand_tick_out("Timer", "fire"), "control: once handed back the tick is handed again");
    }

    // G-ORBITAL-CORE-366: a tick given up after crashing past the limit never fires again, so its due row names no wake;
    // otherwise the kernel's clock re-arms at 0 ms forever.
    #[test]
    fn a_due_row_of_a_given_up_tick_names_no_wake() {
        let kernel = armed();
        kernel.owners.due_ticks.book.lock().given_up.insert(Restarted::Tick("Timer".into(), "fire".into()));
        assert_eq!(kernel.next_deadline_ms(), None);
    }

    // G-ORBITAL-CORE-366: a tick a full mailbox refused names no wake until the mailbox takes a message off.
    #[test]
    fn a_due_row_of_a_tick_a_full_mailbox_refused_names_no_wake_until_the_mailbox_has_room() {
        let kernel = armed();
        kernel.owners.due_ticks.book.lock().held_back.insert(("Timer".to_string(), "fire".to_string()));
        kernel.owners.due_ticks.any_held_back.store(true, Ordering::Release);
        assert_eq!(kernel.next_deadline_ms(), None, "held back: no wake");
        assert!(kernel.owners.due_ticks.release_held_back(), "a message off the mailbox releases it");
        assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "released: the row names the wake again");
    }

    fn fire() -> (String, String) {
        ("Timer".to_string(), "fire".to_string())
    }

    fn chains(kernel: &RuntimeKernel) -> Option<usize> {
        kernel.owners.due_ticks.book.lock().open.get(&fire()).copied()
    }

    // EXEC-CONC-2: a tick is not sent again while its last firing is queued or running.
    #[test]
    fn a_coalesced_due_tick_does_not_reset_the_open_firings_count() {
        let kernel = armed();
        kernel.owners.due_ticks.book.lock().open.insert(fire(), 3);
        assert_eq!(kernel.send_due_tick("Timer", "fire"), DueTickSent::Coalesced);
        assert_eq!(chains(&kernel), Some(3));
    }

    #[test]
    fn control_a_coalesced_due_tick_leaves_a_one_chain_firing_at_one() {
        let kernel = armed();
        assert!(kernel.hand_tick_out("Timer", "fire"));
        assert_eq!(kernel.send_due_tick("Timer", "fire"), DueTickSent::Coalesced);
        assert_eq!(chains(&kernel), Some(1));
    }

    #[test]
    fn a_crash_noted_on_a_message_turn_is_taken_once_from_any_thread() {
        let turn = MailboxTurn::new(1, None, MessageKind::Other, ProcessId::Program);
        turn.note_crash(7);
        let from_elsewhere = { let turn = Arc::clone(&turn); std::thread::spawn(move || turn.take_crash()).join().unwrap() };
        assert_eq!((from_elsewhere, turn.take_crash()), (Some(7), None));
    }

    #[test]
    fn control_a_message_turn_that_never_crashed_has_no_crash_to_take() {
        let turn = MailboxTurn::new(1, None, MessageKind::Other, ProcessId::Program);
        assert_eq!(turn.take_crash(), None);
    }

    #[test]
    fn a_dispatch_for_an_ask_is_admitted_only_by_the_process_answering_that_ask() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let pool = kernel.owner_pool();
        let ask = super::process_drive::AskId::mint();
        let other = super::process_drive::AskId::mint();
        pool.procs.with_or_new(&ProcessId::Program, |proc| proc.answering.push(ask));
        let held = pool.procs.with_or_new(&ProcessId::Program, |proc| (proc.answering.contains(&ask), proc.answering.contains(&other)));
        assert_eq!(held, (true, false));
    }

    #[test]
    fn a_held_process_admits_only_the_answer_continuation_of_the_ask_it_waits_on() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let held = kernel.program_turn().hold_parked_owner(None);
        let ask = super::process_drive::AskId::mint();
        kernel.owner_pool().procs.with_or_new(&ProcessId::Program, |proc| proc.answering.push(ask));
        let post = |for_ask| {
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let into = Arc::clone(&ran);
            let mut reply = super::super::viewer_dispatch::ViewerReply::answered(Ok(Default::default()));
            reply.for_ask = Some(for_ask);
            reply.then_posted(Arc::clone(&kernel), None, Box::new(move |landed| into.store(landed.is_ok(), Ordering::SeqCst)));
            ran
        };
        let other = post(super::process_drive::AskId::mint());
        let answering = post(ask);
        assert!(answering.load(Ordering::SeqCst), "the ask's own continuation waited on the turn that asked");
        assert!(!other.load(Ordering::SeqCst), "control: another ask's continuation waits");
        drop(held);
    }

    #[test]
    fn a_row_dispatch_posted_while_answering_a_programs_ask_has_its_continuation_admitted() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let program = serde_json::json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
            "name": "Rows",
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
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).expect("the program reads")).expect("the program registers");
        kernel.serve_here();
        let held = kernel.program_turn().hold_parked_owner(None);
        let ask = super::process_drive::Answering::outside();
        kernel.owner_pool().procs.with_or_new(&ProcessId::Program, |proc| proc.answering.push(ask.ask()));
        let post = |turn: crate::kernel::Turn<'_>| {
            let start = super::super::viewer_dispatch::DispatchStart::new(super::super::viewer_dispatch::DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() }, |turn| turn.start_dispatch("Line", Some("r1"), "WORK", Value::Null, None, None));
            let dispatch = super::super::viewer_dispatch::ViewerDispatch::new(None, None, start).addressed_to("Line", "r1");
            let reply = turn.send_program_dispatch(dispatch).unwrap_or_else(|_| panic!("the row's dispatch is posted"));
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let into = Arc::clone(&ran);
            reply.then_posted(Arc::clone(&kernel), None, Box::new(move |landed| into.store(landed.is_ok(), Ordering::SeqCst)));
            ran
        };
        let unrelated = post(kernel.program_turn());
        let answering = post(kernel.program_turn().answering(&ask));
        assert!(answering.load(Ordering::SeqCst), "the answering row leg's continuation waited on the ask that waits for it");
        assert!(!unrelated.load(Ordering::SeqCst), "control: an unrelated continuation waits");
        drop(held);
    }
}

#[cfg(test)]
mod replaced_runner_tests {
    use super::*;

    struct DropProbe {
        kernel: std::sync::Weak<RuntimeKernel>,
        free: Arc<orbital_core_base::sync::Mutex<Option<bool>>>,
    }

    impl Runnable for DropProbe {
        fn turn(&self) -> TurnEnd {
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            "probe".to_string()
        }

        fn abandoned(&self) {}
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            if let Some(kernel) = self.kernel.upgrade() {
                *self.free.lock() = Some(kernel.here_runner.get().is_some());
            }
        }
    }

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            crate::config::KernelConfig::default(),
        )
    }

    // G-ORBITAL-CORE-469: the replaced runner's queue drops with it, and its runnables' destructors run.
    #[test]
    fn serving_a_guest_drops_the_replaced_runner_outside_the_lock() {
        let (opener, guest) = (kernel(), kernel());
        let free = Arc::new(orbital_core_base::sync::Mutex::new(None));
        let own = guest.here_runner.get().expect("a new kernel has a runner");
        own.queue().expect("on its own queue").offer(Arc::new(DropProbe { kernel: Arc::downgrade(&guest), free: Arc::clone(&free) }));
        drop(own);
        let (served, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || served.send(guest.serve_as_guest_of(&opener, "guest").is_ok()));
        assert!(done.recv_timeout(std::time::Duration::from_secs(5)).expect("the replaced runner was dropped under the slot's lock"), "the opener shares its queue");
        assert_eq!(*free.lock(), Some(true));
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_guest_of_an_opener_with_no_shareable_queue_is_refused_not_queued() {
        let (opener, guest) = (kernel(), kernel());
        let native = Arc::new(crate::native_host::NativeHost::new(
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            Arc::new(crate::os_host::OsHandles::default()),
        ));
        let sink = Arc::new(
            crate::os_host::completion::KernelCompletionSink::new(
                Arc::clone(&opener),
                native,
                Arc::new(|_: &crate::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {}),
            )
            .on_calling_thread(),
        );
        let served: Arc<dyn OwnerRunner> = sink.clone();
        opener.serve_owners(Arc::downgrade(&served));
        let own = guest.here_runner.get().expect("a new kernel has a runner");

        assert!(matches!(guest.serve_as_guest_of(&opener, "guest"), Err(KernelError::Internal(_))));

        assert!(guest.here_runner.get().is_some_and(|runner| Arc::ptr_eq(&runner, &own)));
        assert!(guest.owners.guest_name.read().is_none());
        assert_eq!(opener.owners.with_here_queue(|queue| queue.rows(guest.owners.id())), Some(Vec::new()));
    }
}

#[cfg(test)]
mod later_answer_tests {
    use super::*;
    use crate::kernel::here_runner::tests::{calling_kernel, held_turn};
    use crate::kernel::scheduler::here::Drained;
    use crate::resumable::{GuestWorkOnce, IoRequest, PendingRequest, RequestId};

    type Done = crate::kernel::guest_hosting::GuestLegDone;

    fn waiting_work(n: u64, dones: &Arc<orbital_core_base::sync::Mutex<Vec<Done>>>) -> PendingRequest {
        let dones = Arc::clone(dones);
        let work = GuestWorkOnce::later(Box::new(move |done| dones.lock().push(done)));
        PendingRequest { id: RequestId::from_raw(n), request: IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None } }
    }

    /// Park a turn whose join is still open: the join, the dones owed, and whether the ask is admitted now.
    fn parked_join() -> (Arc<RuntimeKernel>, LaterJoin, Arc<orbital_core_base::sync::Mutex<Vec<Done>>>, impl Fn() -> bool) {
        let kernel = calling_kernel();
        let parked = kernel.park_for_host(&kernel.program_turn(), held_turn(&kernel), None, true);
        let (pool, who, ask) = (Arc::clone(&parked.pool), parked.who.clone(), parked.asked.ask());
        let admitted = move || pool.procs.with(&who, |proc| proc.answering.contains(&ask)) == Some(true);
        (kernel, parked.join(), Arc::default(), admitted)
    }

    /// Park a turn and start `count` later asks: the dones still owed, and whether the ask is admitted now.
    fn started(count: u64) -> (Arc<orbital_core_base::sync::Mutex<Vec<Done>>>, impl Fn() -> bool) {
        let (kernel, mut join, dones, admitted) = parked_join();
        let later: Vec<_> = (1..=count).map(|n| waiting_work(n, &dones)).collect();
        assert!(join.start(&kernel, &later));
        join.close(|parked, _| drop(parked));
        (dones, move || {
            let _ = &kernel;
            admitted()
        })
    }

    /// What one step that asks two later works leaves pending, replayed over `journal`.
    fn pending_of_a_two_ask_step(kernel: &RuntimeKernel, journal: Vec<crate::resumable::Exchange>) -> Vec<IoRequest> {
        let dones = Arc::default();
        let works = [waiting_work(1, &dones), waiting_work(2, &dones)];
        let (_, end) = kernel.io.run_step(journal, |io| {
            for pending in &works {
                if let IoRequest::GuestWork { work, .. } = &pending.request {
                    let _withheld = io.guest_work("kernel/submit", work.clone(), Vec::new());
                }
            }
        });
        end.pending.iter().cloned().collect()
    }

    // EXEC-CONC-1: two asked dispatches of one step never share the asker's mailbox, so neither runs while the other is parked.
    #[test]
    fn one_step_hands_out_one_later_work_so_two_asked_dispatches_run_one_after_another() {
        assert_eq!(pending_of_a_two_ask_step(&calling_kernel(), Vec::new()).len(), 1);
    }

    #[test]
    fn control_the_second_later_work_is_handed_out_once_the_first_is_answered() {
        let kernel = calling_kernel();
        let first = pending_of_a_two_ask_step(&kernel, Vec::new()).remove(0);
        let answered = crate::resumable::Exchange::new(first, crate::resumable::IoAnswer::Substrate(Ok(orbital_core_base::value::Value::Null)));
        assert_eq!(pending_of_a_two_ask_step(&kernel, vec![answered]).len(), 1);
    }

    // EXEC-CONC-9a: work still out is waited for, never read as a self-wait, before the starter has closed the join.
    #[test]
    fn a_drain_waits_for_later_work_of_a_join_that_is_still_open() {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        let landed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (looked, first_look) = std::sync::mpsc::channel();
        let (ended, drained) = std::sync::mpsc::channel();
        let (pool, seen) = (Arc::clone(&join.parked.pool), Arc::clone(&landed));
        std::thread::spawn(move || {
            let end = pool.with_here_queue(|queue| {
                queue.drain_until(|| {
                    let _sent = looked.send(());
                    seen.load(std::sync::atomic::Ordering::SeqCst)
                })
            });
            let _sent = ended.send(end);
        });
        first_look.recv_timeout(std::time::Duration::from_secs(5)).expect("the drain looked");
        landed.store(true, std::sync::atomic::Ordering::SeqCst);
        done(Ok(orbital_core_base::value::Value::Null));
        assert_eq!(drained.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some(Drained::Ready)));
        drop(join);
    }

    #[test]
    fn control_a_drain_is_idle_once_the_later_work_of_an_open_join_has_landed() {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        done(Ok(orbital_core_base::value::Value::Null));
        let (ended, drained) = std::sync::mpsc::channel();
        let pool = Arc::clone(&join.parked.pool);
        std::thread::spawn(move || {
            let _sent = ended.send(pool.with_here_queue(|queue| queue.drain_until(|| false)));
        });
        assert_eq!(drained.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some(Drained::Idle)));
        drop(join);
    }

    /// Park a turn with one later ask out and the join closed: its hold, the answer owed, what hears the turn back, and
    /// how many asks hold the process.
    fn closed_with_hold() -> (LaterParked, Done, std::sync::mpsc::Receiver<usize>, impl Fn() -> usize) {
        let (kernel, mut join, dones, _admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let done = dones.lock().pop().expect("started");
        let hold = join.parked_hold();
        let (pool, who) = (Arc::clone(&join.parked.pool), join.parked.who.clone());
        let (back, got) = std::sync::mpsc::channel();
        join.close(move |parked, replies| {
            drop(parked);
            let _sent = back.send(replies.len());
        });
        let asking = move || {
            let _ = &kernel;
            pool.procs.with(&who, |proc| proc.asking).unwrap_or(0)
        };
        (hold, done, got, asking)
    }

    #[test]
    fn a_dropped_hold_ends_the_turn_and_a_late_answer_resumes_nothing() {
        let (hold, done, got, asking) = closed_with_hold();
        assert_eq!(asking(), 1, "control: the parked turn holds its process");
        drop(hold);
        assert_eq!(asking(), 0, "the turn dropped with its hold");
        done(Ok(orbital_core_base::value::Value::Null));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }

    #[test]
    fn control_a_held_turn_is_given_back_when_its_answer_lands() {
        let (hold, done, got, _asking) = closed_with_hold();
        done(Ok(orbital_core_base::value::Value::Null));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Ok(1));
        drop(hold);
    }

    #[test]
    fn work_posted_for_a_parked_ask_stays_admitted_until_its_last_answer_lands() {
        let (dones, admitted) = started(2);
        assert!(admitted(), "the starter returned with both answers owed");
        let first = dones.lock().pop().expect("started");
        first(Ok(orbital_core_base::value::Value::Null));
        assert!(admitted(), "one answer is still owed");
    }

    #[test]
    fn control_the_ask_is_no_longer_admitted_once_every_answer_has_landed() {
        let (dones, admitted) = started(1);
        let only = dones.lock().pop().expect("started");
        only(Ok(orbital_core_base::value::Value::Null));
        assert!(!admitted());
    }

    #[test]
    fn the_ask_stays_admitted_between_two_later_runs_of_one_batch() {
        let (kernel, mut join, dones, admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        let first = dones.lock().pop().expect("started");
        first(Ok(orbital_core_base::value::Value::Null));
        assert!(admitted(), "the starter has not closed the batch");
        assert!(join.start(&kernel, &[waiting_work(2, &dones)]));
        join.close(|parked, _| drop(parked));
        assert!(admitted(), "the second run's answer is owed");
    }

    #[test]
    fn control_a_closed_batch_of_two_runs_gives_back_every_reply_and_ends_the_admission() {
        let (kernel, mut join, dones, admitted) = parked_join();
        assert!(join.start(&kernel, &[waiting_work(1, &dones)]));
        assert!(join.start(&kernel, &[waiting_work(2, &dones)]));
        let (back, got) = std::sync::mpsc::channel();
        join.close(move |parked, replies| {
            drop(parked);
            let _sent = back.send(replies.len());
        });
        let owed: Vec<Done> = dones.lock().drain(..).collect();
        owed.into_iter().for_each(|done| done(Ok(orbital_core_base::value::Value::Null)));
        assert_eq!(got.recv_timeout(std::time::Duration::from_secs(5)), Ok(2));
        assert!(!admitted());
    }
}
