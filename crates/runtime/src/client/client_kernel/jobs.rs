//! A client kernel's server work as data. A job is the units one input runs: post a dispatch's legs, record a mount, fetch
//! missing frames, repaint what a fold left stale. Everything a job can already ask is posted at once; what reads an
//! answer waits for that answer's fold. It never waits in place: the client port hands it each answer.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::legs::Answer;
use super::{folded, ClientKernel, Folded};
use crate::client::bridge::{resync_leg, ByTopology, HostTopology, PlannedLeg};
use crate::client::http::BridgeError;
use crate::effects::response::{EventRequest, EventResponse, LegResidence, MountSeed, TransitionRejection};
use crate::embed::wire::AppliedWire;
use crate::embed::FoldSlot;
use crate::kernel::hop::HopFacts;
use crate::kernel::{FramesResync, HopKind, OpId};
use orbital_core_base::value::Value;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

/// What a unit's legs fold into.
#[derive(Clone)]
pub(crate) enum Base {
    /// The response the job has settled so far.
    Carry,
    /// A response of its own: the ones before it are finished and handed out first.
    Fresh(Box<EventResponse>),
}

/// What a mount keeps on each orbital, so a mount can revive the session if the host ends it.
pub(crate) struct Recorded {
    pub(crate) seeds: Vec<MountSeed>,
    pub(crate) payload: Value,
    pub(crate) route: Option<String>,
    pub(crate) crumb: Option<String>,
}

pub(crate) enum Unit {
    /// Post `legs` and fold each answer.
    Post { legs: Vec<PlannedLeg>, base: Base, origin: (String, String) },
    /// Fetch the frames the host numbered past the version held (EXEC-DIST-7).
    Resync { orbital: String, resync: FramesResync },
    /// Repaint the bound traits a fold left stale, once every answer before it folded.
    Rerender,
    Record(Recorded),
    /// Report the state each of these traits holds in the settled response, once every answer before it folded.
    HeldStates(Vec<String>),
    /// The units the host's declared topology posts, picked when the job reaches them.
    ByTopology(ByTopology<Vec<Unit>>),
}

/// What a job asks with one post; it comes back with the answer.
pub(crate) enum Ask {
    Leg(LegAsk),
    Frames { part: usize, rerender: bool },
}

pub(crate) struct LegAsk {
    part: usize,
    already: Vec<(String, String)>,
    client_id: Option<String>,
}

/// One request a job makes.
pub(crate) struct Post {
    pub(crate) orbital: String,
    pub(crate) leg: Box<EventRequest>,
    pub(crate) ask: Ask,
}

/// One step of a job.
pub(crate) enum Advance {
    /// Make these requests (possibly none); the job goes on with their answers.
    Post(Vec<Post>),
    /// A fold's run parked: the job goes on once it lands.
    Folding,
    /// The job is over: the responses it settled, in order, or the first request that failed.
    Done(Result<Vec<EventResponse>, BridgeError>),
}

/// What a job does with a fold that landed.
type Then = Box<dyn FnOnce(&mut Job, &ClientKernel, AppliedWire, &mut Vec<Post>) -> Result<(), BridgeError> + Send>;

/// A fold the job began and has not read, and the request whose answer it folds.
struct Pending {
    slot: FoldSlot,
    asked: Option<Asked>,
    then: Then,
}

struct Asked {
    orbital: String,
    part: usize,
    flight: Option<u64>,
}

/// One response the job settles, and how many requests still fold into it.
struct Part {
    settled: EventResponse,
    out: usize,
}

pub(crate) struct Job {
    units: VecDeque<Unit>,
    /// The parts not yet handed out, in order; the first is number `handed`.
    parts: VecDeque<Part>,
    handed: usize,
    /// Each fold's addition not yet handed out.
    folded: Vec<EventResponse>,
    /// The rejections the job's folds surfaced, in fold order.
    surfaced: Vec<TransitionRejection>,
    /// What failed, with the orbital whose request it was. A failure ends the job once its other requests are answered:
    /// they were posted, so the host runs them.
    failed: VecDeque<(Option<String>, BridgeError)>,
    /// The orbital of the failure [`Advance::Done`] names.
    failed_on: Option<String>,
    op: Option<OpId>,
    pending: Option<Pending>,
}

/// The kernel that answered, and the flight the answered job settles.
#[derive(Clone, Copy)]
pub(crate) struct AnsweredBy {
    pub from: LegResidence,
    pub flight: Option<u64>,
}

impl Job {
    /// `units` run in order, folding into `settled` (none: the first unit brings its own).
    pub(crate) fn new(settled: Option<EventResponse>, units: Vec<Unit>) -> Self {
        Self {
            units: units.into(),
            parts: settled.map(|settled| Part { settled, out: 0 }).into_iter().collect(),
            handed: 0,
            folded: Vec::new(),
            surfaced: Vec::new(),
            failed: VecDeque::new(),
            failed_on: None,
            op: None,
            pending: None,
        }
    }

    /// A job that opens with what the fold behind `slot` made.
    pub(super) fn folding(slot: FoldSlot, then: impl FnOnce(&mut Job, &ClientKernel, AppliedWire, &mut Vec<Post>) -> Result<(), BridgeError> + Send + 'static) -> Self {
        let mut job = Self::new(None, Vec::new());
        job.pending = Some(Pending { slot, asked: None, then: Box::new(then) });
        job
    }

    /// What a [`Self::folding`] job settles and runs, once its fold has landed.
    pub(super) fn open(&mut self, settled: EventResponse, units: Vec<Unit>, surfaced: Vec<TransitionRejection>) {
        self.parts.push_back(Part { settled, out: 0 });
        self.units.extend(units);
        self.surfaced = surfaced;
    }

    pub(super) fn is_folding(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn under(mut self, op: Option<OpId>) -> Self {
        self.op = op;
        self
    }

    pub(crate) fn op(&self) -> Option<OpId> {
        self.op
    }

    /// The folds' additions since the last call, in order; the job's end carries the rest.
    pub(crate) fn take_folded(&mut self) -> Vec<EventResponse> {
        std::mem::take(&mut self.folded)
    }

    /// The rejections the job's folds surfaced, in fold order.
    pub(crate) fn take_surfaced(&mut self) -> Vec<TransitionRejection> {
        std::mem::take(&mut self.surfaced)
    }

    /// The orbital whose request the job failed on; none for a failure of no request.
    pub(crate) fn failed_on(&self) -> Option<&str> {
        self.failed_on.as_deref()
    }

    /// What failed after the failure the job ended with.
    pub(crate) fn also_failed(&self) -> impl Iterator<Item = &(Option<String>, BridgeError)> {
        self.failed.iter()
    }

    /// Run units until one waits for an answer, or the job is over.
    pub(crate) fn advance(&mut self, client: &ClientKernel) -> Advance {
        let mut posts = Vec::new();
        if !self.resume(client, &mut posts) {
            return if posts.is_empty() { Advance::Folding } else { Advance::Post(posts) };
        }
        while let Some(unit) = self.next_unit() {
            if let Err(e) = self.run(client, unit, &mut posts) {
                self.failed.push_back((None, e));
                self.units.clear();
            }
        }
        self.hand_out();
        if self.waits() {
            return Advance::Post(posts);
        }
        match self.failed.pop_front() {
            None => Advance::Done(Ok(self.parts.pop_front().map(|part| part.settled).into_iter().collect())),
            Some((orbital, error)) => {
                self.failed_on = orbital;
                // What the answered requests added is painted all the same.
                self.folded.extend(self.parts.drain(..).filter_map(|part| part.settled.split_outcome().1));
                Advance::Done(Err(error))
            }
        }
    }

    /// `orbital`'s answer to `ask`; the next step.
    pub(crate) fn answered(&mut self, client: &ClientKernel, by: AnsweredBy, orbital: &str, ask: Ask, answer: Answer) -> Advance {
        let part = match &ask {
            Ask::Leg(LegAsk { part, .. }) | Ask::Frames { part, .. } => *part,
        };
        let mut posts = Vec::new();
        // A fold that landed on another thread since the port last looked is read before this answer begins its own.
        self.resume(client, &mut posts);
        let folded = answer.and_then(|answer| match ask {
            Ask::Leg(asked) => {
                self.leg_answered(client, by, orbital, asked, answer);
                Ok(())
            }
            Ask::Frames { rerender, .. } => {
                self.frames_answered(client, by, part, answer, rerender);
                Ok(())
            }
        });
        let asked = Asked { orbital: orbital.to_string(), part, flight: by.flight };
        match (folded, self.pending.as_mut()) {
            (Ok(()), Some(pending)) => pending.asked = Some(asked),
            (folded, _) => self.settle_ask(client, asked, folded, &mut posts),
        }
        match self.advance(client) {
            Advance::Post(more) => {
                posts.extend(more);
                Advance::Post(posts)
            }
            Advance::Folding if !posts.is_empty() => Advance::Post(posts),
            done => done,
        }
    }

    /// One request's answer is folded, or failed.
    fn settle_ask(&mut self, client: &ClientKernel, asked: Asked, folded: Result<(), BridgeError>, posts: &mut Vec<Post>) {
        let Asked { orbital, part, flight } = asked;
        if let Err(e) = folded {
            self.failed.push_back((Some(orbital.clone()), e));
            // The last answer that could close a gap is not coming, so no fold will ask for it (EXEC-DIST-7).
            if let Some(gap) = (!client.embedded.fold_order().open_before(flight)).then(|| client.embedded.kernel().frames_gap()).flatten() {
                posts.push(self.frames(client, &orbital, &gap, part, true));
            }
        }
        self.part(part).out -= 1;
    }

    /// Read the fold the job waits on; false while its run is still parked.
    fn resume(&mut self, client: &ClientKernel, posts: &mut Vec<Post>) -> bool {
        let Some(pending) = self.pending.take() else { return true };
        let Some(landed) = client.take_fold(&pending.slot) else {
            self.pending = Some(pending);
            return false;
        };
        let Pending { asked, then, .. } = pending;
        let folded = landed.map_err(BridgeError::Server).and_then(|applied| then(self, client, applied, posts));
        match (asked, folded) {
            (Some(asked), folded) => self.settle_ask(client, asked, folded, posts),
            (None, Err(e)) => {
                self.failed.push_back((None, e));
                self.units.clear();
            }
            (None, Ok(())) => {}
        }
        true
    }

    /// Whether a request of this job is out.
    fn waits(&self) -> bool {
        self.parts.iter().any(|part| part.out > 0)
    }

    /// The next unit that need not wait for the answers of those before it.
    fn next_unit(&mut self) -> Option<Unit> {
        if matches!(self.units.front()?, Unit::Rerender | Unit::HeldStates(_)) && self.waits() {
            return None;
        }
        self.units.pop_front()
    }

    fn run(&mut self, client: &ClientKernel, unit: Unit, posts: &mut Vec<Post>) -> Result<(), BridgeError> {
        match unit {
            Unit::Post { legs, base, origin } => {
                let part = self.part_of(base);
                if legs.is_empty() {
                    return Ok(());
                }
                if !client.online() {
                    tracing::warn!(
                        target: orbital_core_base::logging::ns::BRIDGE,
                        trait_name = %origin.0, event = %origin.1, legs = legs.len(),
                        "offline client kernel: dropping server legs",
                    );
                    return Ok(());
                }
                let topology = client.topology()?;
                self.hand_out_settled(part);
                for leg in legs {
                    posts.push(self.leg(client, leg, part, topology));
                }
            }
            Unit::Resync { orbital, resync } => {
                client.topology()?;
                let part = self.part_of(Base::Carry);
                self.hand_out_settled(part);
                posts.push(self.frames(client, &orbital, &resync, part, false));
            }
            Unit::Rerender => {
                let turn = client.embedded.kernel().program_turn();
                let _op = self.op.map(|op| turn.enter_op(op));
                let part = self.part_of(Base::Carry);
                self.part(part).settled.fold_rerenders(&turn.rerender_stale());
            }
            Unit::Record(recorded) => client
                .embedded
                .record_mounted(&recorded.seeds, &recorded.payload, recorded.route.as_deref(), recorded.crumb.as_deref())
                .map_err(BridgeError::Server)?,
            Unit::HeldStates(traits) => {
                let turn = client.embedded.kernel().program_turn();
                let part = self.part_of(Base::Carry);
                for trait_name in traits {
                    let held = turn.snapshot_trait(&trait_name, None);
                    if !held.state.is_empty() {
                        self.part(part).settled.states.insert(trait_name, held.state);
                    }
                }
            }
            Unit::ByTopology(units) => {
                for unit in units.select(client.topology()?).into_iter().rev() {
                    self.units.push_front(unit);
                }
            }
        }
        Ok(())
    }

    /// The part a unit with `base` folds into.
    fn part_of(&mut self, base: Base) -> usize {
        match base {
            Base::Carry if !self.parts.is_empty() => {}
            Base::Carry => self.parts.push_back(Part { settled: EventResponse { success: true, ..Default::default() }, out: 0 }),
            Base::Fresh(settled) => self.parts.push_back(Part { settled: *settled, out: 0 }),
        }
        self.handed + self.parts.len() - 1
    }

    fn part(&mut self, part: usize) -> &mut Part {
        &mut self.parts[part - self.handed]
    }

    /// Hand out, in order, the parts nothing folds into any more; the last one is the job's own end.
    fn hand_out(&mut self) {
        while self.parts.len() > 1 && self.parts[0].out == 0 {
            self.folded.extend(self.parts.pop_front().map(|part| part.settled));
            self.handed += 1;
        }
    }

    /// What was settled before a post goes out ahead of the folds it leads to.
    fn hand_out_settled(&mut self, part: usize) {
        let part = self.part(part);
        let (outcome, carried) = std::mem::take(&mut part.settled).split_outcome();
        part.settled = outcome;
        self.folded.extend(carried);
    }

    /// One fold's addition: handed out on its own, with only its outcome (success, transition, error) kept in the
    /// settled response.
    fn add(&mut self, part: usize, addition: EventResponse) {
        let settled = &mut self.part(part).settled;
        settled.success &= addition.success;
        settled.transitioned |= addition.transitioned;
        if addition.error.is_some() {
            settled.error = addition.error.clone();
        }
        self.folded.push(addition);
    }

    fn leg(&mut self, client: &ClientKernel, planned: PlannedLeg, part: usize, topology: HostTopology) -> Post {
        let leg = client.embedded.posted_leg(Arc::unwrap_or_clone(planned.leg), planned.keeps_state, topology);
        self.part(part).out += 1;
        let ask = Ask::Leg(LegAsk { part, already: planned.already_delivered, client_id: leg.client_id.clone() });
        Post { orbital: planned.orbital, leg: Box::new(leg), ask }
    }

    /// Ask `orbital` for the frames the host numbered past the version this kernel holds (EXEC-DIST-7).
    fn frames(&mut self, client: &ClientKernel, orbital: &str, resync: &FramesResync, part: usize, rerender: bool) -> Post {
        let leg = resync_leg(&client.embedded, resync);
        self.part(part).out += 1;
        Post { orbital: orbital.to_string(), leg: Box::new(leg), ask: Ask::Frames { part, rerender } }
    }

    /// Fold one leg's answer; the frames it found missing and the legs it owes are asked for now.
    fn leg_answered(&mut self, client: &ClientKernel, by: AnsweredBy, orbital: &str, asked: LegAsk, answer: EventResponse) {
        let LegAsk { part, already, client_id } = asked;
        let already: Arc<HashSet<(String, String)>> = Arc::new(already.into_iter().collect());
        let ops = answer.frames.as_ref().map(|frames| frames.ops.len() as u32);
        let (answer, slot) = client.fold(self.op, &Arc::new(answer), &already, by.from, by.flight);
        let orbital = orbital.to_string();
        let then: Then = Box::new(move |job, client, applied, posts| {
            job.leg_folded(client, &orbital, part, client_id, folded(&answer, &already, applied), ops, posts)
        });
        self.pending = Some(Pending { slot, asked: None, then });
    }

    fn leg_folded(&mut self, client: &ClientKernel, orbital: &str, part: usize, client_id: Option<String>, mut folded: Folded, ops: Option<u32>, posts: &mut Vec<Post>) -> Result<(), BridgeError> {
        let turn = client.embedded.kernel().program_turn();
        let _op = self.op.map(|op| turn.enter_op(op));
        client.hop(HopKind::Applied, self.op, HopFacts { name: Some(orbital), ops, ..Default::default() });
        self.surfaced.append(&mut folded.surfaced);
        if folded.resync.is_none() {
            folded.addition.fold_rerenders(&turn.rerender_stale());
        }
        self.add(part, folded.addition);
        let topology = client.topology()?;
        let mut asked = Ok(());
        if let Some(resync) = folded.resync {
            asked = client_id
                .ok_or_else(|| BridgeError::InvalidRequest("a frame resync needs the client id the leg was posted under".into()))
                .map(|session| posts.push(self.frames(client, orbital, &FramesResync { session, ..resync }, part, true)));
        }
        for owed in folded.owed {
            posts.push(self.leg(client, PlannedLeg::follow_on(owed), part, topology));
        }
        asked
    }

    fn frames_answered(&mut self, client: &ClientKernel, by: AnsweredBy, part: usize, answer: EventResponse, rerender: bool) {
        if !answer.success {
            return self.frames_folded(client, part, None, rerender);
        }
        let already = Arc::default();
        let (answer, slot) = client.fold(self.op, &Arc::new(answer), &already, by.from, by.flight);
        let then: Then = Box::new(move |job, client, applied, _| {
            let mut folded = folded(&answer, &already, applied);
            job.surfaced.append(&mut folded.surfaced);
            job.frames_folded(client, part, Some(folded.addition), rerender);
            Ok(())
        });
        self.pending = Some(Pending { slot, asked: None, then });
    }

    fn frames_folded(&mut self, client: &ClientKernel, part: usize, mut addition: Option<EventResponse>, rerender: bool) {
        if rerender {
            let turn = client.embedded.kernel().program_turn();
            let _op = self.op.map(|op| turn.enter_op(op));
            addition.get_or_insert_with(|| EventResponse { success: true, ..Default::default() }).fold_rerenders(&turn.rerender_stale());
        }
        if let Some(addition) = addition {
            self.add(part, addition);
        }
    }
}
