//! A client kernel's server work as data. A job is the units one settle runs in order: post a dispatch's legs, record a
//! mount, fetch missing frames, repaint what a fold left stale. Jobs of one kernel run in the order they began (the
//! web's flight order), and whoever holds the transport runs the front one: a blocking bridge in place, or a host
//! through the client port.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::legs::{self, Folds, Legs, Step};
use super::ClientKernel;
use crate::client::bridge::{ByTopology, PlannedLeg};
use crate::client::http::BridgeError;
use crate::effects::response::{EventRequest, EventResponse, MountSeed, TransitionRejection};
use orbital_core_base::value::Value;
use std::collections::VecDeque;

/// What a unit's legs fold into.
#[derive(Clone)]
pub(crate) enum Base {
    /// The response the job has settled so far.
    Carry,
    /// A response of its own: the one settled so far is finished and handed out first.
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
    /// Post `legs` and fold each answer; `flight` is the one they answer, ended when they are.
    Post { legs: Vec<PlannedLeg>, flight: Option<u64>, base: Base, origin: (String, String) },
    /// Fetch the frames the host numbered past `since` (EXEC-DIST-7).
    Resync { orbital: String, client_id: Option<String>, since: u64 },
    /// Repaint the bound traits a fold left stale.
    Rerender,
    Record(Recorded),
    /// The units after this run only if the job has succeeded so far.
    StopUnlessSuccess,
    /// Report the state each of these traits holds now in the settled response.
    HeldStates(Vec<String>),
    /// The units the host's declared topology posts, picked when the job reaches them.
    ByTopology(ByTopology<Vec<Unit>>),
}

/// One step of a job.
pub(crate) enum Advance {
    /// Post `leg` to `orbital` and hand the answer back.
    Post { orbital: String, leg: Box<EventRequest> },
    /// The job is over: the responses it settled, in order.
    Done(Result<Vec<EventResponse>, BridgeError>),
}

pub(crate) struct Job {
    units: VecDeque<Unit>,
    settled: Option<EventResponse>,
    outputs: Vec<EventResponse>,
    running: Option<(Legs, Option<u64>)>,
    folds: Folds,
    /// Each fold's addition not yet handed out, when the folds stream.
    folded: Vec<EventResponse>,
    /// The rejections the job's folds surfaced, in fold order.
    surfaced: Vec<TransitionRejection>,
    /// The orbital whose request the job failed on.
    failed_on: Option<String>,
}

impl Job {
    /// `units` run in order, folding into `settled` (none: the first unit brings its own).
    pub(crate) fn new(settled: Option<EventResponse>, units: Vec<Unit>) -> Self {
        Self {
            units: units.into(),
            settled,
            outputs: Vec::new(),
            running: None,
            folds: Folds::Settle,
            folded: Vec::new(),
            surfaced: Vec::new(),
            failed_on: None,
        }
    }

    /// This job with `surfaced` as the rejections its folds surfaced so far.
    pub(crate) fn surfaced(mut self, surfaced: Vec<TransitionRejection>) -> Self {
        self.surfaced = surfaced;
        self
    }

    /// This job handing out each fold's addition as it is folded ([`Self::take_folded`]); its end carries the rest.
    pub(crate) fn streamed(mut self) -> Self {
        self.folds = Folds::Stream;
        self
    }

    /// The folds' additions since the last call, in order.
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

    /// Run units until one needs an answer, or the job is over.
    pub(crate) fn advance(&mut self, client: &ClientKernel) -> Advance {
        loop {
            let Some(unit) = self.units.pop_front() else {
                return Advance::Done(Ok(self.finish()));
            };
            let step = match unit {
                Unit::Post { legs, flight, base, origin } => {
                    let base = self.base(base);
                    if legs.is_empty() || !client.online() {
                        if !legs.is_empty() {
                            tracing::warn!(
                                target: orbital_core_base::logging::ns::BRIDGE,
                                trait_name = %origin.0, event = %origin.1, legs = legs.len(),
                                "offline client kernel: dropping server legs",
                            );
                        }
                        if let Some(flight) = flight {
                            client.embedded.end_flight(flight);
                        }
                        self.settled = Some(base);
                        continue;
                    }
                    let topology = match client.topology() {
                        Ok(topology) => topology,
                        Err(e) => {
                            if let Some(flight) = flight {
                                client.embedded.end_flight(flight);
                            }
                            self.units.clear();
                            return Advance::Done(Err(e));
                        }
                    };
                    let mut sequence = Legs::new(legs, base, self.folds, topology);
                    let step = sequence.start(client);
                    self.running = Some((sequence, flight));
                    step
                }
                Unit::Resync { orbital, client_id, since } => {
                    let topology = match client.topology() {
                        Ok(topology) => topology,
                        Err(e) => {
                            self.units.clear();
                            return Advance::Done(Err(e));
                        }
                    };
                    let settled = self.carry();
                    let (sequence, step) = Legs::resync(client, &orbital, client_id, since, settled, self.folds, topology);
                    self.running = Some((sequence, None));
                    step
                }
                Unit::Rerender => {
                    let turn = client.embedded.kernel().program_turn();
                    let mut settled = self.carry();
                    settled.fold_rerenders(&turn.rerender_stale());
                    self.settled = Some(settled);
                    continue;
                }
                Unit::Record(recorded) => {
                    let kept = client.embedded.record_mounted(
                        &recorded.seeds,
                        &recorded.payload,
                        recorded.route.as_deref(),
                        recorded.crumb.as_deref(),
                    );
                    if let Err(e) = kept {
                        self.units.clear();
                        return Advance::Done(Err(BridgeError::Server(e)));
                    }
                    continue;
                }
                Unit::HeldStates(traits) => {
                    let turn = client.embedded.kernel().program_turn();
                    let mut settled = self.carry();
                    for trait_name in traits {
                        let held = turn.snapshot_trait(&trait_name, None);
                        if !held.state.is_empty() {
                            settled.states.insert(trait_name, held.state);
                        }
                    }
                    self.settled = Some(settled);
                    continue;
                }
                Unit::StopUnlessSuccess => {
                    if !self.settled.as_ref().is_some_and(|settled| settled.success) {
                        self.units.clear();
                    }
                    continue;
                }
                Unit::ByTopology(units) => match client.topology() {
                    Ok(topology) => {
                        for unit in units.select(topology).into_iter().rev() {
                            self.units.push_front(unit);
                        }
                        continue;
                    }
                    Err(e) => return Advance::Done(Err(e)),
                },
            };
            if let Some(advance) = self.stepped(client, step) {
                return advance;
            }
        }
    }

    /// The answer to the last [`Advance::Post`]; the next step.
    pub(crate) fn answered(&mut self, client: &ClientKernel, answer: legs::Answer) -> Advance {
        let Some((sequence, _)) = self.running.as_mut() else {
            return Advance::Done(Err(BridgeError::InvalidRequest("an answer came for no post in flight".into())));
        };
        let step = sequence.answered(client, answer);
        match self.stepped(client, step) {
            Some(advance) => advance,
            None => self.advance(client),
        }
    }

    /// `Some` when the step is a post to make or the job's end; `None` when the running unit finished and the next goes.
    fn stepped(&mut self, client: &ClientKernel, step: Step) -> Option<Advance> {
        if let Some((sequence, _)) = self.running.as_mut() {
            let (folded, surfaced) = sequence.drain();
            self.folded.extend(folded);
            self.surfaced.extend(surfaced);
            if matches!(&step, Step::Done(done) if done.is_err()) {
                self.failed_on = sequence.orbital().map(str::to_string);
            }
        }
        match step {
            Step::Post { orbital, leg } => Some(Advance::Post { orbital, leg }),
            Step::Done(done) => {
                if let Some((_, Some(flight))) = self.running.take() {
                    client.embedded.end_flight(flight);
                }
                match *done {
                    Ok(sent) => {
                        self.settled = Some(sent);
                        None
                    }
                    Err(e) => {
                        self.units.clear();
                        Some(Advance::Done(Err(e)))
                    }
                }
            }
        }
    }

    fn base(&mut self, base: Base) -> EventResponse {
        match base {
            Base::Carry => self.carry(),
            Base::Fresh(response) => {
                if let Some(settled) = self.settled.take() {
                    match self.folds {
                        Folds::Settle => self.outputs.push(settled),
                        Folds::Stream => self.folded.push(settled),
                    }
                }
                *response
            }
        }
    }

    fn carry(&mut self) -> EventResponse {
        self.settled.take().unwrap_or_else(|| EventResponse { success: true, ..Default::default() })
    }

    fn finish(&mut self) -> Vec<EventResponse> {
        let mut outputs = std::mem::take(&mut self.outputs);
        outputs.extend(self.settled.take());
        outputs
    }
}
