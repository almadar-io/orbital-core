//! The one leg sequence of a client kernel: post each planned leg, revive a session the host ended and post the leg
//! again, fold each answer, post the legs a fold owes, fetch the frames a fold found missing, and roll back a refused
//! optimistic dispatch. It never waits: each step asks for the answer to one post, and whoever holds the transport
//! answers it (a blocking bridge in place, or a host through the client port).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::{ClientKernel, Sent};
use crate::client::bridge::{plan_reseed, resync_leg, PlannedLeg, ReseedPlan, SessionHeld};
use crate::client::http::BridgeError;
use crate::effects::response::{EventRequest, EventResponse, TransitionRejection};
use crate::kernel::TraitSnapshot;
use std::collections::{HashSet, VecDeque};

/// A host's answer to one post: its response, or why there is none.
pub(crate) type Answer = Result<EventResponse, BridgeError>;

/// What undoes a dispatch's local work when its host refuses it.
#[derive(Debug, Clone)]
pub(crate) enum Undo {
    /// The flight's predictions drop: every frame its cascade wrote and every state it moved (EXEC-DIST-3).
    Prediction(u64),
    /// Each trait goes back to the snapshot taken before its seed ran.
    Restore(Vec<(String, TraitSnapshot)>),
}

impl Undo {
    /// Undo the dispatch's local work; what that repainted, for the host to paint: the states restored and, for a
    /// dropped prediction, the frames written back. The bound traits it left stale are the caller's to repaint.
    fn run(&self, client: &ClientKernel) -> EventResponse {
        let turn = client.embedded.kernel().program_turn();
        let mut undone = EventResponse { success: false, ..Default::default() };
        match self {
            Undo::Prediction(layer) => {
                let rolled = turn.drop_prediction(*layer);
                undone.frames = rolled.frames;
                undone.states = rolled.states.into_iter().collect();
            }
            Undo::Restore(snapshots) => {
                for (trait_name, snapshot) in snapshots {
                    if !snapshot.state.is_empty() {
                        undone.states.insert(trait_name.clone(), snapshot.state.clone());
                    }
                    turn.restore_trait(trait_name, None, snapshot.clone());
                }
            }
        }
        undone
    }
}

/// What a planned leg the host fails or refuses does (the web's `sendLegs` flags).
#[derive(Debug, Clone)]
pub(crate) enum Refusal {
    /// Its answer folds as any other.
    Fold,
    /// It rolls back and its refusal is the answer: an optimistic dispatch.
    RollBack(Undo),
    /// It rolls back, its refusal folds and the next leg goes: a mount group.
    RollBackAndFold(Undo),
}

/// One step of a leg sequence.
pub(crate) enum Step {
    /// Post `leg` to `orbital` and hand the answer back.
    Post { orbital: String, leg: EventRequest },
    /// The sequence is over.
    Done(Result<Sent, BridgeError>),
}

/// Where posting one request stands: first try, the reseed legs after the host ended the session, or the retries.
enum Phase {
    First,
    Reseed { plan: ReseedPlan, at: usize, reason: String },
    Retry { left: u32 },
}

/// One request posted with the session revival around it (EXEC-DIST-19, G-CROSS-706).
struct Posting {
    orbital: String,
    leg: EventRequest,
    phase: Phase,
}

enum Posted {
    Ask(Step),
    Answered(Answer),
}

impl Posting {
    fn start(orbital: String, leg: EventRequest) -> (Self, Step) {
        let step = Step::Post { orbital: orbital.clone(), leg: leg.clone() };
        (Self { orbital, leg, phase: Phase::First }, step)
    }

    fn again(&self) -> Step {
        Step::Post { orbital: self.orbital.clone(), leg: self.leg.clone() }
    }

    /// Take the answer to the last post: the next post to make, or the request's answer.
    fn answered(&mut self, client: &ClientKernel, answer: Answer) -> Posted {
        match std::mem::replace(&mut self.phase, Phase::First) {
            Phase::First => match answer {
                Err(BridgeError::SessionEnded(reason)) => {
                    tracing::info!(target: orbital_core_base::logging::ns::BRIDGE, orbital = %self.orbital, %reason, "session refused: mounting again");
                    let plan = plan_reseed(&client.embedded, &SessionHeld { orbital: self.orbital.clone(), entity_id: None, locale: None });
                    self.reseed(plan, 0, reason)
                }
                other => Posted::Answered(other),
            },
            Phase::Reseed { plan, at, reason } => {
                let answer = match answer {
                    Ok(answer) => answer,
                    Err(e) => return Posted::Answered(Err(e)),
                };
                if answer.success || !plan.legs[at].fold_only_on_success {
                    let none = HashSet::new();
                    if let Err(e) = client.embedded.apply_server_response_since(&answer, &none, None) {
                        return Posted::Answered(Err(BridgeError::Server(e)));
                    }
                }
                self.reseed(plan, at + 1, reason)
            }
            Phase::Retry { left } => {
                if answer.is_ok() || left == 0 {
                    return Posted::Answered(answer);
                }
                self.phase = Phase::Retry { left: left - 1 };
                Posted::Ask(self.again())
            }
        }
    }

    /// Post the reseed leg `at`, or, past the last, the refused request again `plan.retries` times.
    fn reseed(&mut self, plan: ReseedPlan, at: usize, reason: String) -> Posted {
        if let Some(reseed) = plan.legs.get(at) {
            let step = Step::Post { orbital: reseed.orbital.clone(), leg: reseed.leg.clone() };
            self.phase = Phase::Reseed { plan, at, reason };
            return Posted::Ask(step);
        }
        if plan.retries == 0 {
            return Posted::Answered(Err(BridgeError::SessionEnded(reason)));
        }
        self.phase = Phase::Retry { left: plan.retries - 1 };
        Posted::Ask(self.again())
    }
}

/// What the request being posted is for.
enum Purpose {
    Leg { orbital: String, already: Vec<(String, String)>, owned: bool, client_id: Option<String> },
    Resync { rerender: bool },
}

/// What one fold adds goes: into the settled response, or out on its own as the answer that brought it is folded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Folds {
    Settle,
    Stream,
}

/// A dispatch's legs, posted in order, each answer folded (the web's `sendLegs`).
pub(crate) struct Legs {
    queue: VecDeque<(PlannedLeg, bool)>,
    refusal: Refusal,
    settled: EventResponse,
    layer: Option<u64>,
    posting: Option<(Posting, Purpose)>,
    folds: Folds,
    /// Each fold's addition, in order, when the folds stream.
    folded: Vec<EventResponse>,
    /// The rejections the folds surfaced, in fold order.
    surfaced: Vec<TransitionRejection>,
    /// The orbital of the last request posted: the one a failure names.
    orbital: Option<String>,
}

impl Legs {
    /// `legs` posted with `refusal` for what the host refuses, folded per `folds` into `settled` under the flight `layer`
    /// (none: a push).
    pub(crate) fn new(legs: Vec<PlannedLeg>, refusal: Refusal, settled: EventResponse, layer: Option<u64>, folds: Folds) -> Self {
        // Streamed, what was settled before the first post goes out ahead of the folds it leads to.
        let (settled, folded) = match folds {
            Folds::Settle => (settled, Vec::new()),
            Folds::Stream => {
                let (outcome, carried) = settled.split_outcome();
                (outcome, carried.into_iter().collect())
            }
        };
        Self {
            queue: legs.into_iter().map(|leg| (leg, true)).collect(),
            refusal,
            settled,
            layer,
            posting: None,
            folds,
            folded,
            surfaced: Vec::new(),
            orbital: None,
        }
    }

    /// The additions and rejections folded since the last call.
    pub(crate) fn drain(&mut self) -> (Vec<EventResponse>, Vec<TransitionRejection>) {
        (std::mem::take(&mut self.folded), std::mem::take(&mut self.surfaced))
    }

    /// The orbital the last request was posted to.
    pub(crate) fn orbital(&self) -> Option<&str> {
        self.orbital.as_deref()
    }

    /// One fold's addition: appended to the settled response, or handed out on its own with only its outcome (success,
    /// transition, error) kept in the settled one.
    fn add(&mut self, addition: EventResponse) {
        if self.folds == Folds::Settle {
            self.settled.append_fold(addition);
            return;
        }
        self.settled.success &= addition.success;
        self.settled.transitioned |= addition.transitioned;
        if addition.error.is_some() {
            self.settled.error = addition.error.clone();
        }
        self.folded.push(addition);
    }

    /// The frames the host numbered past the version this kernel holds, fetched from `orbital` and folded into `settled`
    /// (EXEC-DIST-7, the web's `resyncFrames`).
    pub(crate) fn resync(
        client: &ClientKernel,
        orbital: &str,
        client_id: Option<String>,
        since: u64,
        settled: EventResponse,
        folds: Folds,
    ) -> (Self, Step) {
        let mut legs = Self::new(Vec::new(), Refusal::Fold, settled, None, folds);
        let step = legs.fetch_frames(client, orbital, client_id, since, false);
        (legs, step)
    }

    /// The first step.
    pub(crate) fn start(&mut self, client: &ClientKernel) -> Step {
        self.next_leg(client)
    }

    /// The answer to the last [`Step::Post`]; the next step.
    pub(crate) fn answered(&mut self, client: &ClientKernel, answer: Answer) -> Step {
        let Some((mut posting, purpose)) = self.posting.take() else {
            return Step::Done(Err(BridgeError::InvalidRequest("an answer came for no post in flight".into())));
        };
        match posting.answered(client, answer) {
            Posted::Ask(step) => {
                self.posting = Some((posting, purpose));
                step
            }
            Posted::Answered(answer) => {
                let then = match purpose {
                    Purpose::Leg { orbital, already, owned, client_id } => self.leg_answered(client, orbital, already, owned, client_id, answer),
                    Purpose::Resync { rerender } => self.frames_answered(client, answer, rerender),
                };
                match then {
                    Some(step) => step,
                    None => self.next_leg(client),
                }
            }
        }
    }

    fn post(&mut self, orbital: String, leg: EventRequest, purpose: Purpose) -> Step {
        self.orbital = Some(orbital.clone());
        let (posting, step) = Posting::start(orbital, leg);
        self.posting = Some((posting, purpose));
        step
    }

    fn next_leg(&mut self, client: &ClientKernel) -> Step {
        let Some((planned, owned)) = self.queue.pop_front() else {
            return Step::Done(Ok(Sent::Folded(std::mem::take(&mut self.settled))));
        };
        let sent = if planned.keeps_state { planned.leg } else { client.embedded.stateful_leg(planned.leg) };
        let client_id = sent.client_id.clone();
        let orbital = planned.orbital;
        let purpose = Purpose::Leg { orbital: orbital.clone(), already: planned.already_delivered, owned, client_id };
        self.post(orbital, sent, purpose)
    }

    /// Fold one leg's answer; `Some` when the sequence ends or must post before the next leg.
    fn leg_answered(
        &mut self,
        client: &ClientKernel,
        orbital: String,
        already: Vec<(String, String)>,
        owned: bool,
        client_id: Option<String>,
        answer: Answer,
    ) -> Option<Step> {
        let turn = client.embedded.kernel().program_turn();
        let refusal = if owned { self.refusal.clone() } else { Refusal::Fold };
        let answer = match answer {
            Ok(answer) => answer,
            Err(e) => {
                if let Refusal::RollBack(undo) | Refusal::RollBackAndFold(undo) = &refusal {
                    let mut undone = undo.run(client);
                    // With no response to carry it, a settling caller leaves the repaint for the next one.
                    if self.folds == Folds::Stream {
                        undone.fold_rerenders(&turn.rerender_stale());
                        self.folded.push(undone);
                    }
                }
                return Some(Step::Done(Err(e)));
            }
        };
        if !answer.success {
            match refusal {
                Refusal::RollBack(undo) => {
                    let undone = undo.run(client);
                    let mut refused = answer;
                    carry_undone(&mut refused, undone);
                    refused.fold_rerenders(&turn.rerender_stale());
                    return Some(Step::Done(Ok(Sent::Refused(refused))));
                }
                Refusal::RollBackAndFold(undo) => {
                    let undone = undo.run(client);
                    self.add(undone);
                    self.settled.success = false;
                    if answer.error.is_some() {
                        self.settled.error = answer.error.clone();
                    }
                }
                Refusal::Fold => {}
            }
        }
        let already: HashSet<(String, String)> = already.into_iter().collect();
        let mut folded = match client.fold(&answer, &already, self.layer) {
            Ok(folded) => folded,
            Err(e) => return Some(Step::Done(Err(e))),
        };
        self.surfaced.append(&mut folded.surfaced);
        self.queue.extend(folded.owed.into_iter().map(|routed| (PlannedLeg::follow_on(routed), false)));
        if let Some(resync) = folded.resync {
            self.add(folded.addition);
            return Some(self.fetch_frames(client, &orbital, client_id, resync.since, true));
        }
        folded.addition.fold_rerenders(&turn.rerender_stale());
        self.add(folded.addition);
        None
    }

    fn fetch_frames(&mut self, client: &ClientKernel, orbital: &str, client_id: Option<String>, since: u64, rerender: bool) -> Step {
        self.orbital = Some(orbital.to_string());
        let Some(session) = client_id else {
            return Step::Done(Err(BridgeError::InvalidRequest("a frame resync needs the client id the leg was posted under".into())));
        };
        let request = resync_leg(&client.embedded, &crate::kernel::FramesResync { session, since });
        self.post(orbital.to_string(), request, Purpose::Resync { rerender })
    }

    fn frames_answered(&mut self, client: &ClientKernel, answer: Answer, rerender: bool) -> Option<Step> {
        let answer = match answer {
            Ok(answer) => answer,
            Err(e) => return Some(Step::Done(Err(e))),
        };
        let mut addition = None;
        if answer.success {
            match client.fold(&answer, &HashSet::new(), None) {
                Ok(mut folded) => {
                    self.surfaced.append(&mut folded.surfaced);
                    addition = Some(folded.addition);
                }
                Err(e) => return Some(Step::Done(Err(e))),
            }
        }
        if rerender {
            let turn = client.embedded.kernel().program_turn();
            addition.get_or_insert_with(|| EventResponse { success: true, ..Default::default() }).fold_rerenders(&turn.rerender_stale());
        }
        if let Some(addition) = addition {
            self.add(addition);
        }
        None
    }
}

/// `undone`'s repaint carried on the refused answer `refused`: its restored states, its frames and its rerenders.
fn carry_undone(refused: &mut EventResponse, mut undone: EventResponse) {
    if let Some(frames) = undone.frames.take() {
        match refused.frames.as_mut() {
            Some(held) => held.ops.extend(frames.ops),
            None => refused.frames = Some(frames),
        }
    }
    let error = refused.error.clone();
    refused.append_fold(undone);
    refused.error = error;
}
