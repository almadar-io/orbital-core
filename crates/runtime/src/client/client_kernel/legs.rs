//! The one leg sequence of a client kernel: post each planned leg, revive a session the host ended and post the leg
//! again, fold each answer, post the legs a fold owes, and fetch the frames a fold found missing. It never waits: each step asks for the answer to one post, and whoever holds the transport
//! answers it (a blocking bridge in place, or a host through the client port).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::ClientKernel;
use crate::client::bridge::{plan_reseed, resync_leg, HostTopology, PlannedLeg, ReseedPlan, SessionHeld};
use crate::client::http::BridgeError;
use crate::effects::response::{EventRequest, EventResponse, TransitionRejection};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

/// A host's answer to one post: its response, or why there is none.
pub(crate) type Answer = Result<EventResponse, BridgeError>;

/// One step of a leg sequence.
pub(crate) enum Step {
    /// Post `leg` to `orbital` and hand the answer back.
    Post { orbital: String, leg: Box<EventRequest> },
    /// The sequence is over.
    Done(Box<Answer>),
}

impl Step {
    fn done(answer: Answer) -> Self {
        Self::Done(Box::new(answer))
    }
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
    Answered(Box<Answer>),
}

impl Posted {
    fn done(answer: Answer) -> Self {
        Self::Answered(Box::new(answer))
    }
}

impl Posting {
    fn start(orbital: String, leg: EventRequest) -> (Self, Step) {
        let step = Step::Post { orbital: orbital.clone(), leg: Box::new(leg.clone()) };
        (Self { orbital, leg, phase: Phase::First }, step)
    }

    fn again(&self) -> Step {
        Step::Post { orbital: self.orbital.clone(), leg: Box::new(self.leg.clone()) }
    }

    /// Take the answer to the last post: the next post to make, or the request's answer.
    fn answered(&mut self, client: &ClientKernel, topology: HostTopology, answer: Answer) -> Posted {
        match std::mem::replace(&mut self.phase, Phase::First) {
            Phase::First => match answer {
                Err(BridgeError::SessionEnded(reason)) => {
                    tracing::info!(target: orbital_core_base::logging::ns::BRIDGE, orbital = %self.orbital, %reason, "session refused: mounting again");
                    let plan = plan_reseed(&client.embedded, &SessionHeld { orbital: self.orbital.clone(), entity_id: None, locale: None }, topology);
                    self.reseed(plan, 0, reason)
                }
                other => Posted::done(other),
            },
            Phase::Reseed { plan, at, reason } => {
                let answer = match answer {
                    Ok(answer) => answer,
                    Err(e) => return Posted::done(Err(e)),
                };
                if answer.success || !plan.legs[at].fold_only_on_success {
                    if let Err(e) = client.embedded.fold_answer(Arc::new(answer), Arc::default()) {
                        return Posted::done(Err(BridgeError::Server(e)));
                    }
                }
                self.reseed(plan, at + 1, reason)
            }
            Phase::Retry { left } => {
                if answer.is_ok() || left == 0 {
                    return Posted::done(answer);
                }
                self.phase = Phase::Retry { left: left - 1 };
                Posted::Ask(self.again())
            }
        }
    }

    /// Post the reseed leg `at`, or, past the last, the refused request again `plan.retries` times.
    fn reseed(&mut self, plan: ReseedPlan, at: usize, reason: String) -> Posted {
        if let Some(reseed) = plan.legs.get(at) {
            let step = Step::Post { orbital: reseed.orbital.clone(), leg: Box::new(reseed.leg.clone()) };
            self.phase = Phase::Reseed { plan, at, reason };
            return Posted::Ask(step);
        }
        if plan.retries == 0 {
            return Posted::done(Err(BridgeError::SessionEnded(reason)));
        }
        self.phase = Phase::Retry { left: plan.retries - 1 };
        Posted::Ask(self.again())
    }
}

/// What the request being posted is for.
enum Purpose {
    Leg { orbital: String, already: Vec<(String, String)>, client_id: Option<String> },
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
    queue: VecDeque<PlannedLeg>,
    settled: EventResponse,
    posting: Option<(Posting, Purpose)>,
    folds: Folds,
    /// What the host these legs go to declared.
    topology: HostTopology,
    /// Each fold's addition, in order, when the folds stream.
    folded: Vec<EventResponse>,
    /// The rejections the folds surfaced, in fold order.
    surfaced: Vec<TransitionRejection>,
    /// The orbital of the last request posted: the one a failure names.
    orbital: Option<String>,
}

impl Legs {
    /// `legs` posted, folded per `folds` into `settled`.
    pub(crate) fn new(legs: Vec<PlannedLeg>, settled: EventResponse, folds: Folds, topology: HostTopology) -> Self {
        // Streamed, what was settled before the first post goes out ahead of the folds it leads to.
        let (settled, folded) = match folds {
            Folds::Settle => (settled, Vec::new()),
            Folds::Stream => {
                let (outcome, carried) = settled.split_outcome();
                (outcome, carried.into_iter().collect())
            }
        };
        Self {
            queue: legs.into(),
            settled,
            posting: None,
            folds,
            topology,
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
        topology: HostTopology,
    ) -> (Self, Step) {
        let mut legs = Self::new(Vec::new(), settled, folds, topology);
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
            return Step::done(Err(BridgeError::InvalidRequest("an answer came for no post in flight".into())));
        };
        match posting.answered(client, self.topology, answer) {
            Posted::Ask(step) => {
                self.posting = Some((posting, purpose));
                step
            }
            Posted::Answered(answer) => {
                let answer = *answer;
                let then = match purpose {
                    Purpose::Leg { orbital, already, client_id } => self.leg_answered(client, orbital, already, client_id, answer),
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
        let Some(planned) = self.queue.pop_front() else {
            return Step::done(Ok(std::mem::take(&mut self.settled)));
        };
        let sent = client.embedded.posted_leg(planned.leg, planned.keeps_state, self.topology);
        let client_id = sent.client_id.clone();
        let orbital = planned.orbital;
        let purpose = Purpose::Leg { orbital: orbital.clone(), already: planned.already_delivered, client_id };
        self.post(orbital, sent, purpose)
    }

    /// Fold one leg's answer; `Some` when the sequence ends or must post before the next leg.
    fn leg_answered(
        &mut self,
        client: &ClientKernel,
        orbital: String,
        already: Vec<(String, String)>,
        client_id: Option<String>,
        answer: Answer,
    ) -> Option<Step> {
        let turn = client.embedded.kernel().program_turn();
        let answer = match answer {
            Ok(answer) => answer,
            Err(e) => return Some(Step::done(Err(e))),
        };
        let already: Arc<HashSet<(String, String)>> = Arc::new(already.into_iter().collect());
        let answer = Arc::new(answer);
        let mut folded = match client.fold(&answer, &already) {
            Ok(folded) => folded,
            Err(e) => return Some(Step::done(Err(e))),
        };
        self.surfaced.append(&mut folded.surfaced);
        self.queue.extend(folded.owed.into_iter().map(PlannedLeg::follow_on));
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
            return Step::done(Err(BridgeError::InvalidRequest("a frame resync needs the client id the leg was posted under".into())));
        };
        let request = resync_leg(&client.embedded, &crate::kernel::FramesResync { session, since });
        self.post(orbital.to_string(), request, Purpose::Resync { rerender })
    }

    fn frames_answered(&mut self, client: &ClientKernel, answer: Answer, rerender: bool) -> Option<Step> {
        let answer = match answer {
            Ok(answer) => answer,
            Err(e) => return Some(Step::done(Err(e))),
        };
        let mut addition = None;
        if answer.success {
            match client.fold(&Arc::new(answer), &Arc::default()) {
                Ok(mut folded) => {
                    self.surfaced.append(&mut folded.surfaced);
                    addition = Some(folded.addition);
                }
                Err(e) => return Some(Step::done(Err(e))),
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
