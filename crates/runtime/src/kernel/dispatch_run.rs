//! The one dispatch loop. A dispatch is a [`DispatchRun`]: the seeds to deliver, and for the seed in
//! flight its worklist, visited keys, dispatch memory and place in the seed's stages. The loop moves it
//! one unit at a time (one delivery of the worklist, or one seed scope), and a unit commits to the run
//! only once all its I/O is answered. A blocking host runs the units straight through; an async host
//! runs each with the answers recorded so far and gets [`Progress::Await`] at the first one missing.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::envelope::Origin;
use super::*;
use crate::effects::response::MountSeed;
use crate::resumable::{
    accept_into, number_requests, DispatchContinuation, DispatchError, DispatchOutcomes, Exchange,
    IoAnswer, IoReply, IoRequest, PendingRequest, Progress, StoreAsk, StoreLeg,
};
use crate::row_query::RowWriteOutcome;
use orbital_core_base::envelope::{DeliverRefusal, DeliverRefusalKind, Envelope, EnvelopeVerdict};
use orbital_core_base::value::ValueMap;
use orbital_core_eval::util::visit_key::VisitFrame;

/// Why a unit stopped short: a kernel error, or an I/O answer the unit does not have yet (the unit
/// has put the run and the kernel back as they were before it).
pub(crate) enum Fault {
    Kernel(KernelError),
    Suspended,
}

impl From<KernelError> for Fault {
    fn from(e: KernelError) -> Self {
        Fault::Kernel(e)
    }
}

impl Fault {
    pub(crate) fn into_kernel(self) -> KernelError {
        match self {
            Fault::Kernel(e) => e,
            Fault::Suspended => {
                KernelError::Internal("a dispatch suspended outside a resumable run".to_string())
            }
        }
    }
}

/// One dispatch's worklist. `steps` counts the current settle pass: the deliveries since the worklist last drained
/// after holding more than one (EXEC-QUEUE-4). `wide` is whether it has held more than one since then.
struct Cascade {
    queue: VecDeque<CascadeItem>,
    steps: usize,
    wide: bool,
    drops: VecDeque<keyed_rows::RowDrop>,
    /// The popped delivery's call to another owner, sent and not yet applied (P5-4): the unit that popped it ended with
    /// [`Fault::Suspended`] and the next unit applies the reply where it was popped.
    called: Option<Box<super::owners::PendingCall>>,
}

impl Cascade {
    fn new(queue: VecDeque<CascadeItem>) -> Self {
        Self { queue, steps: 0, wide: false, drops: VecDeque::new(), called: None }
    }

    /// Called right after a delivery is taken off the worklist: the worklist draining to empty ends a settle pass that
    /// fanned out, and the delivery just taken starts the next one with a fresh step count.
    fn settle_pass(&mut self) {
        if !self.queue.is_empty() {
            self.wide = true;
        } else if self.wide {
            self.wide = false;
            self.steps = 0;
        }
    }
}

enum Stage {
    Released(Cascade),
    Scopes {
        idx: usize,
        own: Vec<CascadeItem>,
        fanned: Vec<CascadeItem>,
        drops: VecDeque<keyed_rows::RowDrop>,
        /// The `kernel/queue-*` directives the seed steps staged, applied when the queue is formed.
        directives: Vec<(String, bool)>,
    },
    Main(Cascade),
    /// The one unit another owner called this kernel for (EXEC-CONC-10, step 4c).
    Called(Box<units::CalledStage>),
}

/// A seed that fires a trait's tick instead of delivering an event.
#[derive(Clone)]
struct TickSeed {
    name: String,
    /// The entity id the trait's state is held under.
    state_entity: String,
    /// Run over every row of the trait's entity (the plan's `entity_id` is the placeholder).
    all_rows: bool,
}

struct SeedPlan {
    trait_name: String,
    entity_id: Option<String>,
    event_name: String,
    payload: Value,
    delivery: Option<DeliveryRecord>,
    log: Option<DispatchLog>,
    lifecycle_targets: Vec<String>,
    tick: Option<TickSeed>,
}

struct SeedRun {
    eid: String,
    event_name: String,
    payload: Arc<Value>,
    now: f64,
    seed_scopes: Vec<String>,
    seed_delivery: Arc<Value>,
    visited: DispatchVisits,
    memory: DispatchMemory,
    stage: Stage,
    tick: Option<TickSeed>,
    /// Whether this seed steps in the program session: the deliveries a viewer's dispatch made to the server's traits.
    program: bool,
    /// Whether this seed steps in the run's asker's session: the deliveries a program-session step made for that viewer
    /// to its per-session traits ([`AskerDeliveries`]).
    for_asker: bool,
    /// One event's delivery to one trait, open until its step is done.
    span: tracing::Span,
}

/// The viewer a program-session step worked for and the deliveries it made to that viewer's per-session traits.
struct AskerDeliveries {
    asker: Arc<str>,
    items: VecDeque<CascadeItem>,
}

/// A route mount's `$MOUNT` deliveries and the row they step (EXEC-SEED-7). Boxed in [`DispatchRun`]: the layout pins
/// hold its size.
struct Preamble {
    row: Option<String>,
    deliveries: VecDeque<CascadeItem>,
}

/// A step's transition committed while the step waits on the host (EXEC-QUEUE-11), held by its parked run. Dropped
/// unreached, because its dispatch was dropped or crashed, the state goes back to the one the step left.
pub(crate) struct ParkedCommit {
    commit: Option<ProvisionalCommit>,
    states: Arc<RwLock<StateMachineManager>>,
}

impl ParkedCommit {
    pub(crate) fn commit(&self) -> Option<&ProvisionalCommit> {
        self.commit.as_ref()
    }

    /// The commit, reached by the replay of its step.
    pub(crate) fn reach(mut self: Box<Self>) -> Option<ProvisionalCommit> {
        self.commit.take()
    }
}

impl Drop for ParkedCommit {
    fn drop(&mut self) {
        if let Some(commit) = self.commit.take() {
            let key = commit.session.as_deref().map(|session| format!("{}{}", commit.entity_id, super::dispatch_scope::session_suffix(session)));
            unmove(&mut self.states.write(), Some(key.as_deref().unwrap_or(&commit.entity_id)), &commit);
        }
    }
}

/// Put a trait whose step ended without its transition back to the state the step left, under its state key, unless
/// another dispatch moved it meanwhile.
pub(crate) fn unmove(states: &mut StateMachineManager, state_key: Option<&str>, commit: &ProvisionalCommit) {
    if let Some(held) = states.get_state_mut(&commit.trait_name, state_key) {
        if held.current_state == commit.to {
            *held = commit.from.clone();
        }
    }
}

impl RuntimeKernel {
    /// Hold `commit`, the transition of a step that suspended, in its run.
    pub(crate) fn park_commit(&self, commit: ProvisionalCommit) -> ParkedCommit {
        ParkedCommit { commit: Some(commit), states: Arc::clone(&self.state_manager) }
    }
}

pub(crate) struct DispatchRun {
    trace_seeds: Vec<crate::dispatch_trace::TraceSeed>,
    plans: VecDeque<SeedPlan>,
    /// The `$MOUNT` deliveries of a route mount (EXEC-SEED-7): they settle, asks included, before the first seed begins its own step.
    preamble: Option<Box<Preamble>>,
    seed: Option<SeedRun>,
    outcomes: DispatchOutcomes,
    locale: Option<String>,
    origin: Origin,
    /// The transition the step in flight committed when it suspended (G-CROSS-259).
    provisional: Option<Box<ParkedCommit>>,
    /// The deliveries this run made from a viewer's session to traits of the server's orbitals: stepped as one more
    /// seed, in the program session, when everything else is done (EXEC-DIST-9).
    program_deliveries: VecDeque<CascadeItem>,
    /// The deliveries this run's program-session steps made for a viewer to that viewer's per-session traits: stepped as
    /// one more seed, in the viewer's session, when everything else is done (EXEC-DIST-9). Boxed: the layout pins hold
    /// the run's size.
    asker_deliveries: Option<Box<AskerDeliveries>>,
    /// Whether the whole run steps in the program session: a store driver answering an ask (EXEC-STORE-4), whichever
    /// session asked. The driver is the store seam, with no viewer of its own: in the asking session its steps would read
    /// that session's `@user`, a store ask of its own when the identity is store-bound.
    program: bool,
    /// The run's first seed continues a program-session step a viewer asked for (the completion of a keyed ask that
    /// step made): it steps as that step did, for the same asker (EXEC-FIELD-3).
    continues_program_step: bool,
    /// One step and no cascade (`kernel/step` on a hosted guest, EXEC-METAL-7): the seed steps on its trait alone, its asks
    /// parking and resuming as any run's, and nothing it emits, releases or drops is queued.
    isolated: bool,
    /// Open from the run's start to its end, across every ask it parks on.
    span: tracing::Span,
    /// Who the run steps for, fixed when it starts (the thread that drives it later decides nothing). Boxed: the layout
    /// pins hold the run's size.
    context: Box<viewer_scope::RunContext>,
}

impl DispatchRun {
    pub(crate) fn dispatch_id(&self) -> u64 {
        self.origin.seq
    }

    /// The viewer session the run was started for, `None` for the program session.
    pub(crate) fn session(&self) -> Option<&str> {
        self.context.session()
    }

    /// The reply slot of the call to another owner the run's seed in flight is parked on (P5-4).
    pub(crate) fn parked_owner_call(&self) -> Option<&Arc<super::owners::CalledSlot>> {
        match &self.seed.as_ref()?.stage {
            Stage::Released(cascade) | Stage::Main(cascade) => cascade.called.as_deref().map(super::owners::PendingCall::slot),
            _ => None,
        }
    }

    /// The event of the seed in flight, which names a dispatch parked on its ask.
    fn parked_event(&self) -> String {
        self.seed
            .as_ref()
            .map(|seed| seed.event_name.clone())
            .unwrap_or_default()
    }
}

enum Flow {
    More,
    Done,
}


/// How an inbound envelope was received: judged and refused, or admitted and started as a dispatch.
pub enum InboundStart {
    Declined(EnvelopeVerdict),
    Admitted(Box<Result<Progress<DispatchOutcomes>, DispatchError>>),
}

impl RuntimeKernel {
    /// Run an inbound [`Envelope`] as a fresh dispatch of `envelope.event` with `envelope.payload` at its target,
    /// carrying the envelope's hop and causal id so the emits it makes continue the chain (EXEC-QUEUE-9). The
    /// verdict is `Accepted` once the dispatch has run, `Duplicate` for an id already accepted from the sender,
    /// `Rejected` for `hop-cap`, `unknown-instance`, or `down` when the dispatch itself failed.
    pub fn dispatch_envelope(&self, envelope: Envelope) -> EnvelopeVerdict {
        self.contain_dispatch(|| Ok::<_, KernelError>(self.dispatch_envelope_uncontained(&envelope)))
            .unwrap_or_else(|error| Self::envelope_down(&envelope, &error))
    }

    fn dispatch_envelope_uncontained(&self, envelope: &Envelope) -> EnvelopeVerdict {
        let _lane = match self.enter_lane(None) {
            Ok(lane) => lane,
            Err(error) => return Self::envelope_down(envelope, &error),
        };
        let _restore = self.restore_on_crash(_lane.is_outermost());
        let admitted = match self.admit_envelope(envelope) {
            Ok(admitted) => admitted,
            Err(verdict) => return verdict,
        };
        // The receiving listener's `when` guard, judged here against the emit it heard (EXEC-QUEUE-9): a guard that
        // does not pass takes the envelope and runs nothing, as a local listen does (owner 2026-11-12, G-ORB-325).
        if !self.envelope_listen_passes(envelope) {
            tracing::debug!(envelope = %envelope.id, event = %envelope.event, "envelope:listen-guard-blocked");
            return EnvelopeVerdict::Accepted;
        }
        let run = self.run_of_envelope(envelope.event.clone(), envelope.payload.clone(), admitted);
        match self.run_straight_through(run) {
            Ok(_) => EnvelopeVerdict::Accepted,
            Err(error) => Self::envelope_down(envelope, &error),
        }
    }

    /// Whether the listener `envelope` was sent to passes its `when` guard; an envelope naming no heard emit, or a
    /// listener with no guard, passes.
    fn envelope_listen_passes(&self, envelope: &Envelope) -> bool {
        let (Some(listen), Some(source_trait), Some(target)) =
            (&envelope.listen, envelope.from.trait_name.as_deref(), envelope.to.trait_name.as_deref())
        else {
            return true;
        };
        let source = self.emit_source(source_trait);
        let Some(guard) = self
            .listener_manager
            .matching(&listen.event, &source)
            .into_iter()
            .find(|l| l.trait_name == target && l.triggers == envelope.event)
            .and_then(|l| l.guard)
        else {
            return true;
        };
        let Ok(config) = self.listener_config(target) else {
            return false;
        };
        let from = self.current_state_name(target, None);
        super::listen_guard_passes(&guard, &listen.payload, &from, config, &crate::kernel::DispatchView::default())
    }

    fn envelope_down(envelope: &Envelope, error: &KernelError) -> EnvelopeVerdict {
        tracing::error!(
            target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
            envelope = %envelope.id,
            error = %error,
            "envelope:dispatch-failed",
        );
        EnvelopeVerdict::Rejected(DeliverRefusal {
            kind: DeliverRefusalKind::Down,
            id: envelope.id.clone(),
        })
    }

    /// [`Self::dispatch_envelope`] as a resumable dispatch: the host answers the dispatch's asks, and `Accepted`
    /// is its `Progress::Done`.
    pub fn start_dispatch_envelope(&self, envelope: Envelope) -> InboundStart {
        let lane = match self.enter_lane(None) {
            Ok(lane) => lane,
            Err(error) => return InboundStart::Admitted(Box::new(Err(error.into()))),
        };
        let admitted = match self.admit_envelope(&envelope) {
            Ok(admitted) => admitted,
            Err(verdict) => return InboundStart::Declined(verdict),
        };
        let run = self.run_of_envelope(envelope.event, envelope.payload, admitted);
        InboundStart::Admitted(Box::new(self.drive_entry(lane, Self::continuation_of(run))))
    }

    fn run_of_envelope(
        &self,
        event: String,
        payload: Value,
        admitted: super::envelope::Admitted,
    ) -> DispatchRun {
        let mut run = self.run_of_each(&admitted.targets, None, &event, payload, None, None);
        run.origin.inbound = Some(admitted.inbound);
        run
    }
}

use super::lane;

mod entry;
pub(crate) use entry::DispatchPeak;
mod drive;
mod units;
pub(crate) use units::{CalledReply, CalledUnit};
