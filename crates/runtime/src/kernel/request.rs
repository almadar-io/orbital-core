//! The one request lifecycle every server-role host runs an events request through (EXEC-DIST): [`RuntimeKernel::open_request`]
//! refuses, admits, seeds and plans it in one fixed order, and [`RuntimeKernel::finish_request`] answers it from the
//! outcomes its dispatch made. A host runs the dispatch between the two and decides nothing.

use super::session_life::{RequestSession, SessionEnded};
use super::view_record::FrameWrite;
use super::*;
use crate::effects::MountSeed;
use crate::process_result::{ProcessEventResult, RUNTIME_SINGLETON};
use orbital_core_base::failure::SessionRefusal;

/// A request the kernel refused before any dispatch: the code and status every host answers it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFailure {
    pub code: &'static str,
    pub status: u16,
    pub message: String,
}

impl RequestFailure {
    fn of(code: &'static str, status: u16, message: impl Into<String>) -> Self {
        Self { code, status, message: message.into() }
    }

    /// `(message, code, status)`, as a host that answers a failure by those three reports it.
    pub fn into_parts(self) -> (String, &'static str, u16) {
        (self.message, self.code, self.status)
    }
}

impl From<SessionEnded> for RequestFailure {
    fn from(ended: SessionEnded) -> Self {
        let refusal = SessionRefusal::of(ended.reserved).refusal();
        Self::of(refusal.code, refusal.status, ended.to_string())
    }
}

/// What the host knows of a request that the request does not say.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestCaller {
    /// The request came from a browser: one naming no client runs in a scratch session of its own.
    pub wire: bool,
    /// The request is a declared external input of its target trait.
    pub input: bool,
    /// The door's `client` option: `Some(true)` a client's door (an events route), `Some(false)` a door that is the
    /// program's own, `None` unstated (G-CROSS-959).
    pub client: Option<bool>,
}

impl RequestCaller {
    /// The channel [`crate::RuntimeKernel::refusal`] admits this caller's request on (G-CROSS-959, deny by default):
    /// a declared input is `Input`; a `wire` request is a client's unless its door states `client: false`; a request
    /// with no `wire` is the program's unless its door states `client: true`.
    pub fn channel(&self) -> crate::effects::response::RequestChannel {
        use crate::effects::response::RequestChannel;
        match (self.input, self.client.unwrap_or(self.wire)) {
            (true, _) => RequestChannel::Input,
            (false, true) => RequestChannel::Client,
            (false, false) => RequestChannel::Program,
        }
    }
}

/// What a request's dispatch runs.
pub enum RequestPlan {
    /// A declared external input of the trait.
    Input { trait_name: String },
    /// The event to the trait the request names.
    Targeted { trait_name: String, delivery: Option<DeliveryRecord>, log: Option<DispatchLog> },
    /// A mount batch: the seeds asked for, those the session has not already seeded, and the rows it restored.
    Mount { seeds: Vec<MountSeed>, unseeded: Vec<MountSeed>, restored_rows: ValueMap },
    /// The event to each trait of the orbital whose held state handles it.
    Discover { handlers: Vec<String>, held: HashMap<String, String> },
}

/// A request admitted, its carried states and rows seeded, and what its dispatch runs.
pub struct RequestRun {
    pub orbital: String,
    pub request: EventRequest,
    pub entity_id: String,
    pub payload: Value,
    pub plan: RequestPlan,
    session: Option<String>,
    /// The admitted session, held for the run's life: a scratch session's frames go when it drops.
    _admitted: RequestSession,
}

impl RequestRun {
    /// The client's session the request runs in; `None` for the program session and a scratch one.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The session the request's run steps in: the client's, or the scratch one it was given; `None` the program session.
    pub fn runs_in(&self) -> Option<&str> {
        match &self._admitted {
            RequestSession::Scratch(entry) => entry.scratch_id(),
            _ => self.session(),
        }
    }

    /// The admission the run holds, for a host that queues the run behind a process a parked dispatch holds.
    pub fn admitted(&self) -> &RequestSession {
        &self._admitted
    }
}

/// A request answered before any dispatch, or opened to run.
pub enum Opened {
    Answered(EventResponse),
    Run(Box<RequestRun>),
}

impl RuntimeKernel {
    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn admit_or_refuse(&self, client: Option<&str>, mounting: bool, wire: bool) -> Result<RequestSession, RequestFailure> {
        self.turn_here().admit_or_refuse(client, mounting, wire)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn answer_frames_since(&self, request: &EventRequest) -> Option<EventResponse> {
        self.turn_here().answer_frames_since(request)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn open_request(&self, orbital: &str, request: &EventRequest, caller: RequestCaller) -> Result<Opened, RequestFailure> {
        self.turn_here().open_request(orbital, request, caller)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn finish_request(&self, run: &RequestRun, outcomes: &[(String, ProcessEventResult)]) -> EventResponse {
        self.turn_here().finish_request(run, outcomes)
    }

    #[deprecated(note = "P-058 2b: name the turn (program_turn / host_turn(Some))")]
    pub fn echo_held_states(&self, response: &mut EventResponse, seed_trait: &str, entity_id: Option<&str>) {
        self.turn_here().echo_held_states(response, seed_trait, entity_id)
    }
}

impl crate::kernel::Turn<'_> {
    /// Admit `request` into its session (EXEC-DIST-19), refused as every host names it.
    pub fn admit_or_refuse(&self, client: Option<&str>, mounting: bool, wire: bool) -> Result<RequestSession, RequestFailure> {
        self.admit_request(client, mounting, wire).map_err(RequestFailure::from)
    }

    /// The answer to a request that asks for the frames it is missing: a client of frame protocol 2 declares it here
    /// whatever the request is, and the `framesSince` answer is the one that protocol is owed (EXEC-DIST-7). `None` for
    /// a request that is no such ask.
    pub fn answer_frames_since(&self, request: &EventRequest) -> Option<EventResponse> {
        if request.frames_protocol > 1 {
            self.declare_frames_protocol(request.frames_protocol);
        }
        let since = request.frames_since?;
        Some(match self.frames_since_for(since, request.frames_protocol) {
            Some(frames) => EventResponse { success: true, frames: Some(frames), ..Default::default() },
            None => EventResponse::error("this host keeps no frames for the session: mount again"),
        })
    }

    /// Open `request` against `orbital`, in one fixed order: the orbital (after the refusals for an input caller, which
    /// answers an unknown orbital as it answers an undeclared input), the refusals that need no session (locale, the
    /// caller's channel, carried state, `$UNMOUNT`), the session's admission and mount record, the frames the client
    /// asks for, the carried states and rows, the payload check, and the plan. A request that fails before the
    /// orbital is known leaves no session and no mount behind.
    pub fn open_request(&self, orbital: &str, request: &EventRequest, caller: RequestCaller) -> Result<Opened, RequestFailure> {
        let route = || {
            self.ensure_orbital_loaded(orbital).map_err(|e| RequestFailure::of("EVENT_PROCESSING_ERROR", 500, e.to_string()))?;
            self.get_orbital(orbital).ok_or_else(|| RequestFailure::of("ORBITAL_NOT_FOUND", 404, format!("Orbital not found: {orbital}")))
        };
        let routed = if caller.input { None } else { Some(route()?) };
        if let Some(refused) = self.refusal(orbital, request, caller.channel()) {
            let locale = refused.rejections.as_ref().and_then(|r| r.first()).is_some_and(|r| r.code == TransitionRejectionCode::LocaleNotDeclared);
            return match locale {
                true => Err(RequestFailure::of("LOCALE_NOT_DECLARED", 400, refused.error.unwrap_or_default())),
                false => Ok(Opened::Answered(refused)),
            };
        }
        if let Some(released) = self.release_request(orbital, request) {
            return Ok(Opened::Answered(released));
        }
        let detail = match routed {
            Some(detail) => detail,
            None => route()?,
        };
        let admitted = self.admit_or_refuse(request.client_id.as_deref(), RuntimeKernel::request_mounts(request), caller.wire)?;
        self.record_request_mount(orbital, request);
        let (restored, session) = match &admitted {
            RequestSession::Client { restored, active } => (restored.clone(), Some(active.session().to_string())),
            _ => (Default::default(), None),
        };
        let _in_session = session.as_deref().map(|session| self.enter_session(session));
        if let Some(answer) = self.answer_frames_since(request) {
            return Ok(Opened::Answered(answer));
        }
        if caller.input && request.target_trait.is_none() {
            return Err(RequestFailure::of("NO_TRAIT", 400, "program/dispatch: an input request names its trait"));
        }
        let payload = self.request_payload(request, request.payload.clone().unwrap_or(Value::Null));
        let entity_id = self.seed_carried_request(request).unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
        let rejected = |targets: &[(&str, &str)]| {
            let refusal = self.payload_rejection(targets.iter().copied(), &payload)?;
            self.refusals.note(super::refusals::RefusalKind::EntryPayload);
            Some(EventResponse::error(refusal))
        };
        let plan = if caller.input {
            let trait_name = request.target_trait.clone().unwrap_or_default();
            if let Some(rejected) = rejected(&[(trait_name.as_str(), request.event.as_str())]) {
                return Ok(Opened::Answered(rejected));
            }
            RequestPlan::Input { trait_name }
        } else if let Some(seeds) = request.mount_batch().filter(|seeds| !seeds.is_empty()) {
            let targets: Vec<(&str, &str)> = seeds.iter().map(|seed| (seed.r#trait.as_str(), seed.event.as_str())).collect();
            if let Some(rejected) = rejected(&targets) {
                return Ok(Opened::Answered(rejected));
            }
            let plan = self.prepare_mount(&restored, seeds, request.traits.as_deref(), request.entity_by_trait.as_ref(), Some(&entity_id));
            RequestPlan::Mount { seeds: seeds.to_vec(), unseeded: plan.unseeded, restored_rows: plan.restored_rows }
        } else if request.mount_batch().is_some() {
            RequestPlan::Mount { seeds: Vec::new(), unseeded: Vec::new(), restored_rows: ValueMap::new() }
        } else if let Some(trait_name) = request.target_trait.clone() {
            if !self.program().trait_definitions.contains_key(&trait_name) {
                let refusal = orbital_core_base::failure::Refusal::TRAIT_NOT_FOUND;
                return Err(RequestFailure::of(refusal.code, refusal.status, format!("Trait not found: {trait_name}")));
            }
            if let Some(rejected) = rejected(&[(trait_name.as_str(), request.event.as_str())]) {
                return Ok(Opened::Answered(rejected));
            }
            RequestPlan::Targeted { trait_name, delivery: request.delivery.clone(), log: request.dispatch_log.clone() }
        } else {
            let handlers = match request.traits.as_ref() {
                Some(declared) => declared.iter().map(|carried| carried.r#trait.clone()).collect(),
                None => self.discover_handlers(&detail.traits, Some(&entity_id), &request.event),
            };
            let held = self.held_states(&detail.traits, Some(&entity_id));
            let targets: Vec<(&str, &str)> = handlers.iter().map(|handler| (handler.as_str(), request.event.as_str())).collect();
            if let Some(rejected) = rejected(&targets) {
                return Ok(Opened::Answered(rejected));
            }
            RequestPlan::Discover { handlers, held }
        };
        Ok(Opened::Run(Box::new(RequestRun { orbital: orbital.to_string(), request: request.clone(), entity_id, payload, plan, session, _admitted: admitted })))
    }

    /// The answer to an opened request, from the outcomes its dispatch made: the response folded from them, the frames
    /// sealed, the whole orbital's held states echoed, the hops the host ran and the emit sources stamped.
    pub fn finish_request(&self, run: &RequestRun, outcomes: &[(String, ProcessEventResult)]) -> EventResponse {
        let entity = Some(run.entity_id.as_str());
        let event = run.request.event.as_str();
        let (mut response, seed_trait) = match &run.plan {
            RequestPlan::Input { trait_name } | RequestPlan::Targeted { trait_name, .. } => {
                let mut response = EventResponse::from_process_results(outcomes, trait_name, event);
                self.seal_outcomes(&mut response, outcomes, entity, false);
                (response, Some(trait_name.as_str()))
            }
            RequestPlan::Mount { seeds, restored_rows, .. } => {
                let (seed_trait, seed_event) = seeds.first().map_or(("", event), |seed| (seed.r#trait.as_str(), seed.event.as_str()));
                let mut response = EventResponse::from_process_results(outcomes, seed_trait, seed_event);
                let mut writes = self.frame_writes(outcomes, entity, true);
                writes.extend(restored_rows.iter().filter_map(|(trait_name, row)| {
                    Some((self.trait_frame_key(trait_name), FrameWrite::Fields(row.as_object()?.clone())))
                }));
                self.seal_frames(&mut response, writes);
                (response, Some(seed_trait).filter(|trait_name| !trait_name.is_empty()))
            }
            RequestPlan::Discover { handlers, held } => {
                let mut response = EventResponse::from_discovery(outcomes, handlers, event, held.clone());
                self.seal_outcomes(&mut response, outcomes, entity, false);
                (response, None)
            }
        };
        if let Some(seed_trait) = seed_trait {
            self.echo_held_states(&mut response, seed_trait, entity);
        }
        response.stamp_hops(outcomes);
        self.stamp_emitted_sources(&mut response);
        response
    }

    /// The whole orbital's held states under `states` (`EventResponse.states` is the whole-orbital snapshot): every trait
    /// of the orbital `seed_trait` belongs to, at its current state or its initial one while nothing has touched it; the
    /// states the dispatch produced stay as they are.
    pub fn echo_held_states(&self, response: &mut EventResponse, seed_trait: &str, entity_id: Option<&str>) {
        let Some(detail) = self.orbital_of_trait(seed_trait).and_then(|orbital| self.get_orbital(&orbital)) else {
            return;
        };
        for (name, state) in self.held_states(&detail.traits, entity_id) {
            response.states.entry(name).or_insert(state);
        }
    }
}
