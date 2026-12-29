//! Who owns each trait's state, and which `listens` edges cross owners (P-057 Phase 4, the owners fact). An owner is
//! the unit Erlang calls a process: a viewer's session, the program's one shared instance (a `boot` trait or a store
//! driver), or a keyed row (EXEC-STEP-1a). A delivery along an edge that crosses owners is a message from one owner to
//! another; one that stays inside an owner is that owner's own work. Both kernels read this fact from
//! `program/inputs { owners: true }` and never derive it again.

use super::*;
use super::scheduler::{Runnable, TurnEnd};
use super::step_effects::fetch_entity_named;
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
use std::collections::{BTreeMap, BTreeSet};
use orbital_core_base::schema::types::StepOwner;
use orbital_core_base::schema::{entity_accesses, AccessVia, EntityAccess, SExpression};

mod admission;
mod calls;
mod due_ticks;
mod host_asks;
mod host_door;
mod mailbox;
mod parked;
mod run;
mod surface;

// public paths
pub use mailbox::{CompletionKind, HostWork, OwnerCompletion, Receipt};
pub use parked::YieldedTurn;
pub use calls::{CalledAnswer, NestedCrossing};
pub use due_ticks::DueTickSent;
pub use host_door::{HostSlot, StartClaim};
pub use surface::{CallerScope, HostHandle, OwnerRunner};
// crate paths
pub(crate) use mailbox::{MessageKind, SentUnit, MAILBOX_BOUND};
pub(in crate::kernel) use mailbox::PageOpening;
pub(crate) use run::{contained, MailboxTurn};
pub(crate) use parked::SessionCallTurn;
pub(crate) use host_asks::{HostAnswering, LaterJoin, LaterParked};
pub(crate) use calls::{CalledSlot, ChildWait, OwnerCall, PendingCall};
pub(crate) use due_ticks::DueWaiter;
pub(crate) use surface::TurnStats;
#[cfg(any(test, doc))]
pub(crate) use host_asks::HostParked;
pub(super) use calls::UnitOwner;
// names the root and sibling modules use (siblings see them through `use super::*`)
use mailbox::{refused_text, Deposit, HeldInstance, Owed, Proc, Procs, Queued, Slot, Turned, RANK_LAST};
use admission::{admitted_for, CompletionFacts};
use run::{owner_label, Unrun};
use parked::ParkCounts;
use host_asks::Asked;
use calls::{CallCounts, Called};
use due_ticks::{DueTicks, Restarted, TickMail};
// test-only names
#[cfg(test)]
use host_asks::AskingHold;
#[cfg(test)]
use parked::Resume;
#[cfg(test)]
use due_ticks::{Firing, FiringStep};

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

/// One access one step of a trait may perform: a transition from `from` on `event`, a tick, or (no `from`) a listened
/// delivery that triggers `event`: its guard, and the row a keyed one makes and drops.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct StepAccess {
    trait_name: String,
    from: Option<String>,
    event: Option<String>,
    tick: Option<String>,
    access: EntityAccess,
}

/// Every [`StepAccess`] of the program `next` holds, read once when it is published.
pub(super) fn step_accesses_of(next: &super::program_snapshot::ProgramSnapshot) -> Vec<StepAccess> {
    let mut steps = BTreeSet::new();
    let declared = |entity: &str| next.entity_definitions.contains_key(entity);
    // Only a literal name is known at load; a binding or an expression is the run's to resolve.
    let fetch_name = |name: &Value| match name {
        Value::String(_) => fetch_entity_named(name, &BindingContext::new(), declared).ok(),
        _ => None,
    };
    let accesses = |expressions: &mut dyn Iterator<Item = &SExpression>| {
        let mut found = BTreeSet::new();
        expressions.for_each(|expr| entity_accesses(expr, &fetch_name, &mut found));
        found.retain(|access| access.via != AccessVia::Binding || declared(&access.entity));
        found
    };
    for (name, def) in next.trait_definitions.iter() {
        for transition in &def.state_machine.transitions {
            for access in accesses(&mut transition.guard.iter().chain(transition.effects.iter().flatten())) {
                for from in transition.from.states() {
                    steps.insert(StepAccess {
                        trait_name: name.clone(),
                        from: Some(from.to_string()),
                        event: Some(transition.event.clone()),
                        tick: None,
                        access: access.clone(),
                    });
                }
            }
        }
        for tick in def.ticks.iter().flatten() {
            for access in accesses(&mut tick.at.iter().chain(tick.guard.iter()).chain(tick.effects.iter())) {
                steps.insert(StepAccess { trait_name: name.clone(), from: None, event: None, tick: Some(tick.name.to_string()), access });
            }
        }
    }
    for (target, listeners) in next.listeners.all() {
        let entity = next.trait_definitions.get(target).and_then(|def| def.linked_entity.clone()).unwrap_or_else(|| target.clone());
        for listener in listeners {
            let mut found = accesses(&mut listener.guard.as_deref().into_iter());
            // A `per` key makes the row (EXEC-STEP-1a) and drops it once it is quiet (EXEC-STEP-1b).
            if listener.key.is_some() {
                found.extend(["create", "delete"].map(|op| EntityAccess { op, entity: entity.clone(), via: AccessVia::Keyed }));
            }
            steps.extend(found.into_iter().map(|access| StepAccess {
                trait_name: target.clone(),
                from: None,
                event: Some(listener.triggers.clone()),
                tick: None,
                access,
            }));
        }
    }
    steps.into_iter().collect()
}

impl RuntimeKernel {
    /// The owner class of `trait_name`'s state, as the registration stored it; a name no program holds has no
    /// declaration and is a session's.
    pub fn owner_class(&self, trait_name: &str) -> OwnerClass {
        self.program().owner_classes.get(trait_name).copied().unwrap_or(OwnerClass::Session)
    }

    /// `{ traits: [{ trait, owner, declaredProgram, programPlaced, visitorReachable }], edges: [{ event, from?, to,
    /// triggers, keyed, crossing }], steps: [{ trait, from?, on?, tick?, op, entity, via }] }`, each list in name
    /// order. `programPlaced` is the owner class `shared`, the program's one process; placement is not authority.
    /// An edge crosses owners when it is keyed (its target is a row, an owner of its own), when its target's
    /// owner class differs from its source's, or when it names no source trait and its target is not a session
    /// trait (any emitter may reach that shared owner).
    pub fn owners_fact(&self) -> Value {
        let program = self.program();
        let mut names: Vec<String> = program.trait_definitions.keys().cloned().collect();
        names.sort();
        let traits: Vec<Value> = names
            .iter()
            .map(|name| {
                let declared = program.trait_definitions.get(name).and_then(|def| def.declared_step_owner());
                let class = self.owner_class(name);
                Value::object(ValueMap::from_iter([
                    ("trait".into(), Value::string(name.clone())),
                    ("owner".into(), Value::string(class.as_str())),
                    ("declaredProgram".into(), Value::Bool(declared == Some(StepOwner::Program))),
                    ("programPlaced".into(), Value::Bool(class == OwnerClass::Shared)),
                    ("visitorReachable".into(), Value::Bool(program.visitor_traits.contains(name))),
                ]))
            })
            .collect();
        let steps: Vec<Value> = program
            .step_accesses
            .iter()
            .map(|step| {
                let mut row = ValueMap::default();
                row.insert("trait".into(), Value::string(step.trait_name.clone()));
                for (key, held) in [("from", &step.from), ("on", &step.event), ("tick", &step.tick)] {
                    if let Some(held) = held {
                        row.insert(key.into(), Value::string(held.clone()));
                    }
                }
                row.insert("op".into(), Value::string(step.access.op));
                row.insert("entity".into(), Value::string(step.access.entity.clone()));
                row.insert("via".into(), Value::string(step.access.via.as_str()));
                Value::object(row)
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
        Value::object(ValueMap::from_iter([
            ("traits".into(), Value::array(traits)),
            ("edges".into(), Value::array(edges)),
            ("steps".into(), Value::array(steps)),
        ]))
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

/// What one owner sends another (EXEC-CONC-11): deliveries along crossing edges, in the order the sender made them,
/// or a tick's firing on rows the receiver owns, in the session that armed them (`None` for the program session).
pub(crate) enum OwnerMessage {
    /// A delivery along a crossing edge: a call nobody waits on. It carries what a call carries but the reply (P-058 W3).
    Deliver(Box<SentUnit>),
    /// `due`: sent by a due tick's firing, which stays open until this firing on the receiver ends. `context` is the sender's,
    /// in the session that armed the rows (`None` for the program session). `join` names the asked firing a session's
    /// tick answers.
    Tick { trait_name: String, tick: String, rows: Vec<(String, String)>, due: bool, mail: TickMail, join: Option<u64>, context: Arc<super::viewer_dispatch::RunContext> },
    /// A host's answer to a keyed ask one of this owner's rows made, run by the sink that booked the ask.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Completion(OwnerCompletion),
    /// One unit of a viewer's dispatch on state this owner runs: stepped here and replied to its caller, who waits.
    Call(Box<super::dispatch_run::CalledUnit>, OwnerCall),
    /// One tick a tick pass found due (P-058 L4): fired over its trait's rows in the program session, as a message of
    /// its own. The one door of every due tick: the timer's and a host's own pass alike; a pass that wants what the
    /// tick moved waits on `waiter`.
    DueTick { trait_name: String, tick: String, waiter: Option<Box<DueWaiter>>, asked_by_host: Option<u64>, context: Arc<super::viewer_dispatch::RunContext>, join: Option<u64> },
    /// The rest of a cascade this owner's turn yielded (P5-1b): at the front of its mailbox, never refused by the bound.
    /// The ask is the one its message was admitted for ([`OwnerMessage::for_ask`]): every later piece of that message
    /// is admitted as its first was.
    Continue(Box<YieldedTurn>, Option<super::process_drive::AskId>),
    /// The end of a session this scheduler runs (EXEC-DIST-9): run in the owner's turn, never refused by the bound.
    /// `ended` is told once it has run, for a host's thread that waits on it (P-058 L8).
    /// `if_quiet`: the session's last piece of ended work asks it to look whether it is quiet; its own turn decides.
    EndSession { session: String, ended: Option<super::call::Callee<()>>, if_quiet: bool, context: Arc<super::viewer_dispatch::RunContext> },
    /// A viewer's dispatch begun off the scheduler threads (P-058 P5-3), run as its session's message; its caller waits.
    Dispatch(Box<super::viewer_dispatch::ViewerMessage>),
    /// A store ask's driver pass, the first message of its frame (EXEC-STORE-4): every completion of the frame's asks
    /// runs after it has ended.
    Pass(Box<super::store_park::DriverPass>),
    /// Mail to a store driver's process (EXEC-STORE-4): an ask, or the end of one.
    Driver(super::store_park::DriverMail),
    /// A store driver to the frame of a call it answered or ended: the frame ends, in a turn of its own (EXEC-STORE-4).
    CallEnded,
    /// A host's raw run (a start, or the resume of a run parked without holding its process) waiting for its process to
    /// be free (EXEC-CONC-2): it runs as the process's message, and a run it starts takes its process's hold as a host's
    /// raw start does (P-058 W19b-3, one queue).
    HostRun { work: HostWork, context: Arc<super::viewer_dispatch::RunContext>, kind: MessageKind, origin: Origin },
    /// The continuation of a viewer's dispatch that has run and landed, run with its answer as its process's message.
    Answer { answer: Box<super::viewer_dispatch::AnswerContinuation>, context: Arc<super::viewer_dispatch::RunContext> },
    /// The end of one process by `proc/submit` `drop`: its last message.
    Drop { id: ProcessId, done: Box<dyn FnOnce(Result<(), ProcFailure>) + Send> },
}

pub use super::scheduler::UNITS_PER_TURN;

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
    /// Whether scheduler threads run this pool's mailboxes; else the calling thread does ([`super::scheduler::driven`]).
    threads: std::sync::atomic::AtomicBool,
    /// Whether this pool's program follows a controlled schedule ([`RuntimeKernel::follow_schedule`]): set once, never
    /// taken back. It is read wherever a message is queued or passes a schedule point, so a program that follows none
    /// takes no lock and counts no reference to find that out.
    follows: std::sync::atomic::AtomicBool,
    /// The due ticks the program's tick passes sent the program's mailbox (P-058 L4).
    due_ticks: DueTicks,
    /// The wake of this pool's kernel's host, whichever scheduler runs the pool.
    pub(crate) host: Arc<super::scheduler::HostHook>,
    /// The deliveries and ticks sent to a full mailbox and refused (`sendsRefused`).
    sends_refused: std::sync::atomic::AtomicU64,
    /// Viewers' dispatches sent to session kernels and not answered, and the viewers with one running (P5-3).
    viewer_dispatches: super::viewer_dispatch::ViewerBook,
    /// How many waits this pool has numbered.
    waits_made: std::sync::atomic::AtomicU64,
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
    /// The program's trace switch: read once per put, so a mailbox times a message only while hops are on.
    trace: Arc<crate::dispatch_trace::TraceSwitch>,
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod posted_dispatch_tests;

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod store_call_tests;

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod shared_row_read_tests;

#[cfg(test)]
mod due_tick_wake_tests;

#[cfg(test)]
mod held_tick_wake_tests;

#[cfg(test)]
mod replaced_runner_tests;

#[cfg(test)]
mod later_answer_tests;
