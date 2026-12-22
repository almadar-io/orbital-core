//! The one dispatch loop. A dispatch is a [`DispatchRun`]: the seeds to deliver, and for the seed in
//! flight its worklist, visited keys, dispatch memory and place in the seed's stages. The loop moves it
//! one unit at a time (one delivery of the worklist, or one seed scope), and a unit commits to the run
//! only once all its I/O is answered. A host that answers at once has its asks answered at the ask point; an async host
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
    /// A call this unit waited on ended without an answer: the named end, passed on (EXEC-CALL-1).
    Down(super::call::Down),
    Suspended,
}

impl From<KernelError> for Fault {
    fn from(e: KernelError) -> Self {
        Fault::Kernel(e)
    }
}

impl Fault {
    pub(crate) fn into_dispatch(self) -> crate::resumable::DispatchError {
        match self {
            Fault::Down(down) => crate::resumable::DispatchError::Down(down),
            other => crate::resumable::DispatchError::Kernel(other.into_kernel()),
        }
    }

    pub(crate) fn into_kernel(self) -> KernelError {
        match self {
            Fault::Kernel(e) => e,
            Fault::Down(down) => down.into(),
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
        /// The `kernel/submit` queue directives the seed steps staged, applied when the queue is formed.
        directives: Vec<(String, bool)>,
        /// The drops the `ROW_INIT`s of the keyed rows the seed made owe, judged once the seed has stepped (EXEC-STEP-1a).
        owed: Option<Box<VecDeque<keyed_rows::RowDrop>>>,
    },
    /// The keyed rows the seed is addressed to that its scopes hold no instance of yet are made next (EXEC-STEP-1a).
    MakeRows,
    /// The `ROW_INIT`s of the keyed rows the seed made, stepped before the seed; the drops they owe wait for it. Boxed: only
    /// a seed to an unmade keyed row takes it.
    Made(Box<MadeStage>),
    Main(Cascade),
    /// The one unit another owner called this kernel for (EXEC-CONC-13).
    Called(Box<units::CalledStage>),
}

impl Stage {
    /// The seed's scopes, from the first, owing `owed`.
    fn scopes(owed: Option<Box<VecDeque<keyed_rows::RowDrop>>>) -> Self {
        Stage::Scopes { idx: 0, own: Vec::new(), fanned: Vec::new(), drops: VecDeque::new(), directives: Vec::new(), owed }
    }
}

/// [`Stage::Made`]'s cascade of `ROW_INIT`s and the drops they owe.
struct MadeStage {
    cascade: Cascade,
    owed: VecDeque<keyed_rows::RowDrop>,
}

/// A seed that fires a trait's tick instead of delivering an event.
#[derive(Clone)]
struct TickSeed {
    name: Box<str>,
    /// The entity id the trait's state is held under.
    state_entity: Box<str>,
    /// Run over every row of the trait's entity (the plan's `entity_id` is the placeholder).
    all_rows: bool,
    /// A due tick's firing: the rows it sends other processes are chains of it.
    due: bool,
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
    /// Whether the seed steps as the program (EXEC-FIELD-3): a completion routed to one of its program-wide traits.
    program: bool,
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
    /// The viewer whose session this seed steps in: the deliveries program-session steps made for that viewer to its
    /// per-session traits ([`AskerDeliveries`]).
    for_asker: Option<Arc<str>>,
    /// One event's delivery to one trait, open until its step is done.
    span: tracing::Span,
}

/// The deliveries program-session steps made for viewers to their per-session traits, one group per viewer in the order
/// they were made.
struct AskerDeliveries {
    groups: VecDeque<(Arc<str>, VecDeque<CascadeItem>)>,
}

impl AskerDeliveries {
    fn push(&mut self, asker: Arc<str>, item: CascadeItem) {
        match self.groups.back_mut() {
            Some((last, items)) if *last == asker => items.push_back(item),
            _ => self.groups.push_back((asker, VecDeque::from([item]))),
        }
    }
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
    records: Arc<super::dispatch_scope::ProcessRecords>,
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
            unmove(&self.records, &commit);
        }
    }
}

/// Put a trait whose step ended without its transition back to the state the step left, in the record of the process
/// that committed it, unless another dispatch moved it meanwhile.
pub(super) fn unmove(records: &super::dispatch_scope::ProcessRecords, commit: &ProvisionalCommit) {
    let Some(process) = commit.process.as_ref() else { return };
    records.unmove_commit(process.key_ref(), commit);
}

impl RuntimeKernel {
    /// Hold `commit`, the transition of a step that suspended, in its run.
    pub(crate) fn park_commit(&self, commit: ProvisionalCommit) -> ParkedCommit {
        ParkedCommit { commit: Some(commit), records: Arc::clone(&self.records) }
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
    /// Set on the isolated run of a guest with no host. Boxed: the layout pins hold the run's size.
    pub(in crate::kernel) contained: Option<Box<Contained>>,
    /// Open from the run's start to its end, across every ask it parks on.
    span: tracing::Span,
    /// Who the run steps for, fixed when it starts (the thread that drives it later decides nothing). Boxed: the layout
    /// pins hold the run's size.
    context: Box<viewer_scope::RunContext>,
}

/// The `kernel/step` of a guest with no host: one seed stepped as `process_event` steps it, answered unreleased.
pub(crate) struct Contained {
    /// A delivery step's `@event`; a step that is no delivery reads none.
    pub(crate) view: Option<crate::kernel::DispatchView>,
    pub(crate) guards_only: bool,
    /// A dry step: the traits of each store driver it asks, as they stood.
    pub(in crate::kernel) held: Option<Arc<orbital_core_base::sync::Mutex<Vec<crate::kernel::kernel_introspect::StepRestore>>>>,
}

impl DispatchRun {
    /// The scratch of this run: its answerer and outside-step call facts.
    pub(crate) fn run_scratch(&self) -> &Arc<super::run_scratch::RunScratch> {
        self.context.run_scratch()
    }

    pub(crate) fn dispatch_id(&self) -> u64 {
        self.origin.seq
    }

    /// The reference the run's own work is attributed to.
    #[cfg(test)]
    pub(crate) fn dispatch(&self) -> Option<viewer_scope::DispatchRef> {
        self.context.dispatch()
    }

    /// The trait the run's first seed steps, before any seed began.
    pub(crate) fn first_trait(&self) -> Option<&str> {
        self.plans.front().map(|plan| plan.trait_name.as_str())
    }

    /// The viewer session the run was started for, `None` for the program session.
    pub(crate) fn session(&self) -> Option<&str> {
        self.context.session()
    }

    /// The reply slot of the call to another owner the run's seed in flight is parked on (P5-4).
    pub(crate) fn parked_owner_call(&self) -> Option<&Arc<super::owners::CalledSlot>> {
        match &self.seed.as_ref()?.stage {
            Stage::Released(cascade) | Stage::Main(cascade) => cascade.called.as_deref().map(super::owners::PendingCall::slot),
            Stage::Made(made) => made.cascade.called.as_deref().map(super::owners::PendingCall::slot),
            _ => None,
        }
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

    #[cfg(test)]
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

    /// Post an inbound [`Envelope`] to this unit's kernel as a message of its program process (P-058 step 11 W13: a routed
    /// unit is a kernel process): the program's mailbox orders it among the program's work, the kernel runs it, and its
    /// verdict comes back on the reply. On the calling-thread scheduler the caller runs what is runnable before it returns.
    pub fn post_envelope(&self, envelope: Envelope) -> EnvelopeReply {
        self.program_turn().post_envelope(envelope)
    }
}

/// Where a posted envelope's verdict lands.
pub struct EnvelopeReply {
    id: String,
    judged: Arc<std::sync::Mutex<Option<EnvelopeVerdict>>>,
    admission: Admission,
    landing: Landing,
}

/// The id an admitted envelope took in the receiver's journal, held until its dispatch ends well or fails.
type Admission = Arc<std::sync::Mutex<Option<super::envelope::AdmittedId>>>;

fn release_admission(admission: &Admission) {
    if let Some(admitted) = admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        admitted.release();
    }
}

enum Landing {
    Sent(super::viewer_dispatch::ViewerReply),
    Ran(Result<DispatchOutcomes, KernelError>),
}

impl EnvelopeReply {
    /// Wait for the verdict.
    pub fn wait(self) -> EnvelopeVerdict {
        let EnvelopeReply { id, judged, admission, landing } = self;
        let result = match landing {
            Landing::Sent(reply) => reply.wait(),
            Landing::Ran(ran) => ran.map_err(DispatchError::from),
        };
        Self::verdict(&id, &judged, &admission, result)
    }

    /// Run `then` with the verdict once it lands, on the thread that lands it, at once when it has.
    pub fn when_ready(self, then: impl FnOnce(EnvelopeVerdict) + Send + 'static) {
        let EnvelopeReply { id, judged, admission, landing } = self;
        match landing {
            Landing::Sent(reply) => reply.when_ready(move |result| then(Self::verdict(&id, &judged, &admission, result))),
            Landing::Ran(ran) => then(Self::verdict(&id, &judged, &admission, ran.map_err(DispatchError::from))),
        }
    }

    /// The receiver's verdict: what it judged before running anything, else `Accepted` once it ran; a full mailbox is
    /// `mailbox-full`, any other end `down`.
    fn verdict(id: &str, judged: &std::sync::Mutex<Option<EnvelopeVerdict>>, admission: &Admission, result: Result<DispatchOutcomes, DispatchError>) -> EnvelopeVerdict {
        if let Some(verdict) = judged.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            return verdict;
        }
        let kind = match result {
            Ok(_) => return EnvelopeVerdict::Accepted,
            Err(DispatchError::Down(super::call::Down::Refused(_))) => DeliverRefusalKind::MailboxFull,
            Err(error) => {
                release_admission(admission);
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, envelope = %id, error = %error, "envelope:dispatch-failed");
                DeliverRefusalKind::Down
            }
        };
        EnvelopeVerdict::Rejected(DeliverRefusal { kind, id: id.to_string() })
    }
}

impl crate::kernel::Turn<'_> {
    #[cfg(test)]
    /// Run an inbound [`Envelope`] as a fresh dispatch of `envelope.event` with `envelope.payload` at its target,
    /// carrying the envelope's hop and causal id so the emits it makes continue the chain (EXEC-QUEUE-9). The
    /// verdict is `Accepted` once the dispatch has run, `Duplicate` for an id already accepted from the sender,
    /// `Rejected` for `hop-cap`, `unknown-instance`, or `down` when the dispatch itself failed.
    pub(crate) fn dispatch_envelope(&self, envelope: Envelope) -> EnvelopeVerdict {
        self.contain_dispatch(|| Ok::<_, KernelError>(self.dispatch_envelope_uncontained(&envelope)))
            .unwrap_or_else(|error| RuntimeKernel::envelope_down(&envelope, &error))
    }

    #[cfg(test)]
    fn dispatch_envelope_uncontained(&self, envelope: &Envelope) -> EnvelopeVerdict {
        let early: Arc<std::sync::Mutex<Option<EnvelopeVerdict>>> = Arc::default();
        let admission = Admission::default();
        let ran = self.run_here(Self::envelope_start(Arc::clone(&early), Arc::clone(&admission), envelope.clone()));
        if let Some(verdict) = early.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            return verdict;
        }
        match ran {
            Ok(_) => EnvelopeVerdict::Accepted,
            Err(error) => {
                release_admission(&admission);
                RuntimeKernel::envelope_down(envelope, &error)
            }
        }
    }

    /// [`RuntimeKernel::post_envelope`].
    pub fn post_envelope(&self, envelope: Envelope) -> EnvelopeReply {
        let judged: Arc<std::sync::Mutex<Option<EnvelopeVerdict>>> = Arc::default();
        let id = envelope.id.clone();
        let admission = Admission::default();
        let landing = match self.post_entry(Self::envelope_start(Arc::clone(&judged), Arc::clone(&admission), envelope)) {
            drive::Entry::Sent { reply, program, here } => {
                if here && program.here_runner.get().is_some() {
                    (reply.landing())(super::scheduler::host_wait::queue_wake(program.owner_pool()));
                    // A post from inside a turn is refused the drain; its verdict lands through the reply.
                    if let Err(error) = super::scheduler::host_wait::drain_here_until(program.owner_pool(), || reply.ready()) {
                        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %error, "a posted envelope's work was not run before returning");
                    }
                }
                Landing::Sent(reply)
            }
            drive::Entry::Refused(error) => Landing::Ran(Err(error)),
        };
        EnvelopeReply { id, judged, admission, landing }
    }

    /// The start of an inbound envelope's dispatch: judged, its listener's guard read, then run; a verdict reached before
    /// anything runs goes to `judged`.
    fn envelope_start(
        judged: Arc<std::sync::Mutex<Option<EnvelopeVerdict>>>,
        admission: Admission,
        envelope: Envelope,
    ) -> impl for<'t> FnOnce(&crate::kernel::Turn<'t>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static {
        move |kernel| {
            let envelope = &envelope;
            kernel.admit_entry()?;
            let admitted = match kernel.admit_envelope(envelope) {
                Ok(admitted) => admitted,
                Err(verdict) => {
                    *judged.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verdict);
                    return Ok(Progress::Done(Vec::new()));
                }
            };
            *admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(super::envelope::AdmittedId::new(
                Arc::clone(&kernel.kernel().deliveries),
                &envelope.from.instance,
                envelope.seq,
                &envelope.id,
            ));
            // The receiving listener's `when` guard, judged here against the emit it heard (EXEC-QUEUE-9): a guard that
            // does not pass takes the envelope and runs nothing, as a local listen does (owner 2026-11-12, G-ORB-325).
            if !kernel.envelope_listen_passes(envelope)? {
                tracing::debug!(envelope = %envelope.id, event = %envelope.event, "envelope:listen-guard-blocked");
                *judged.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(EnvelopeVerdict::Accepted);
                return Ok(Progress::Done(Vec::new()));
            }
            let run = kernel.run_of_envelope(envelope.event.clone(), envelope.payload.clone(), admitted)?;
            kernel.drive_entry(RuntimeKernel::continuation_of(run))
        }
    }

    /// Whether the listener `envelope` was sent to passes its `when` guard; an envelope naming no heard emit, or a
    /// listener with no guard, passes.
    fn envelope_listen_passes(&self, envelope: &Envelope) -> Result<bool, KernelError> {
        let (Some(listen), Some(source_trait), Some(target)) =
            (&envelope.listen, envelope.from.trait_name.as_deref(), envelope.to.trait_name.as_deref())
        else {
            return Ok(true);
        };
        let source = self.kernel().emit_source(source_trait);
        let Some(guard) = self.kernel()
            .program()
            .listeners
            .matching(&listen.event, &source)
            .into_iter()
            .find(|l| l.trait_name == target && l.triggers == envelope.event)
            .and_then(|l| l.guard)
        else {
            return Ok(true);
        };
        let Ok(viewer) = self.session_user() else {
            return Ok(false);
        };
        let from = self
            .current_state_of(target, None)
            .ok_or_else(|| KernelError::Internal(format!("listening trait {target} has no state")))?;
        Ok(self.listen_guard_passes(crate::kernel::ListenGuard {
            guard: &guard,
            trait_name: target,
            row: crate::process_result::RUNTIME_SINGLETON,
            source_payload: &listen.payload,
            from: &from,
            now: self.stamp_now(),
            user: &viewer,
            view: &crate::kernel::DispatchView::default(),
        }))
    }

    #[cfg(test)]
    /// [`Self::dispatch_envelope`] as a resumable dispatch: the host answers the dispatch's asks, and `Accepted`
    /// is its `Progress::Done`.
    pub(crate) fn start_dispatch_envelope(&self, envelope: Envelope) -> InboundStart {
        if let Err(error) = self.kernel().program_turn().admit_entry() {
            return InboundStart::Admitted(Box::new(Err(error.into())));
        }
        let admitted = match self.admit_envelope(&envelope) {
            Ok(admitted) => admitted,
            Err(verdict) => return InboundStart::Declined(verdict),
        };
        let run = match self.run_of_envelope(envelope.event, envelope.payload, admitted) {
            Ok(run) => run,
            Err(error) => return InboundStart::Admitted(Box::new(Err(error.into()))),
        };
        InboundStart::Admitted(Box::new(self.drive_entry(RuntimeKernel::continuation_of(run))))
    }

    fn run_of_envelope(
        &self,
        event: String,
        payload: Value,
        admitted: super::envelope::Admitted,
    ) -> Result<DispatchRun, KernelError> {
        let mut run = self.run_of_each(&admitted.targets, None, &event, payload, None, None)?;
        run.origin.inbound = Some(admitted.inbound);
        Ok(run)
    }
}

mod entry;
pub(crate) use entry::{unwinding, DispatchPeak};
mod drive;
mod units;
pub(crate) use units::{CalledReply, CalledUnit};

#[cfg(test)]
mod keyed_asker_tests;
#[cfg(test)]
mod resumed_identity_tests;

/// Work the asking process runs on its own turns, in steps: a self step is a run of its own, anything another owner does
/// is a later ask, and each answer resumes the next step through the asker's mailbox (EXEC-CONC-9a).
pub(crate) enum OwnNext {
    Run(Box<crate::resumable::DispatchContinuation>, SelfTail),
    Wait(crate::resumable::GuestWorkOnce, OwnResume),
    Done(Result<orbital_core_base::value::Value, crate::effects::executor::SubstrateFailure>),
}

pub(crate) type OwnStart = Box<dyn FnOnce(&crate::kernel::Turn<'_>) -> OwnNext + Send>;
pub(crate) type SelfTail = Box<dyn FnOnce(&crate::kernel::Turn<'_>, Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) -> OwnNext + Send>;
pub(crate) type OwnResume = Box<dyn FnOnce(&crate::kernel::Turn<'_>, Result<orbital_core_base::value::Value, crate::effects::executor::SubstrateFailure>) -> OwnNext + Send>;

pub(crate) struct OwnLeg {
    pub(crate) answer_to: OwnAnswer,
    pub(crate) at: OwnAt,
}

pub(crate) enum OwnAnswer {
    /// The ask of this dispatch's step that the work answers.
    Ask(crate::resumable::IoRequest),
    /// Work posted as an entry of its own.
    Posted(crate::kernel::guest_hosting::GuestLegDone),
}

pub(crate) enum OwnAt {
    Start(OwnStart),
    Running(Box<crate::resumable::DispatchContinuation>, SelfTail),
    Waiting(OwnResume, Option<Result<orbital_core_base::value::Value, crate::effects::executor::SubstrateFailure>>),
}
