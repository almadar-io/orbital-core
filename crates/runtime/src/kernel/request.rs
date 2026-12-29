//! The one request lifecycle every server-role host runs an events request through (EXEC-DIST): [`RuntimeKernel::open_request`]
//! refuses, admits, seeds and plans it in one fixed order, and [`RuntimeKernel::finish_request`] answers it from the
//! outcomes its dispatch made. A host runs the dispatch between the two and decides nothing.

use super::page_circuit::{DecidingPage, PageGate};
use super::session_life::{NextRequest, RequestSession, SessionEnded};
use super::view_record::FrameWrite;
use super::*;
use crate::effects::response::RequestPlace;
use crate::effects::MountSeed;
use crate::process_result::{ProcessEventResult, RUNTIME_SINGLETON};
use orbital_core_base::failure::{Refusal, SessionRefusal};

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

    fn refused(refusal: Refusal, message: impl Into<String>) -> Self {
        Self::of(refusal.code, refusal.status, message)
    }

    fn no_orbital(named: &str) -> Self {
        Self::of("ORBITAL_NOT_FOUND", 404, format!("program/dispatch: no orbital declares {named}"))
    }

    /// A numbered request whose number was opened, given up or is already waiting (EXEC-CONC-8).
    pub(super) fn stale(place: &RequestPlace) -> Self {
        Self::of("REQUEST_STALE", 409, format!("request {} of its client was already taken or given up: it is not run again", place.number))
    }

    /// A numbered request its session has no room to keep waiting.
    pub(super) fn no_room(place: &RequestPlace) -> Self {
        Self::refused(Refusal::DISPATCH_REFUSED, format!("request {} waits for an earlier one and its session holds as many waiting requests as it may", place.number))
    }

    pub(super) fn misplaced(place: &RequestPlace) -> Self {
        Self::refused(Refusal::INVALID_REQUEST, format!("request {} names {} as its client's lowest unanswered number, which is past its own", place.number, place.floor))
    }

    /// The kernel stopped serving its processes before the request's turn came.
    pub(super) fn never_opened() -> Self {
        Self::refused(Refusal::DISPATCH_ENDED, "the request was dropped before its turn to open came")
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
#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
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
            (true, true) => RequestChannel::ClientInput,
            (true, false) => RequestChannel::Input,
            (false, true) => RequestChannel::Client,
            (false, false) => RequestChannel::Program,
        }
    }
}

/// The route page whose line decided a request at the door, and the trait it barred when it refused.
struct DoorPage {
    page: DecidingPage,
    barred: Option<String>,
}

/// Why the door answered a refusal that carries no rejection, and the declared trait it refused, when one did.
struct DoorWhy {
    code: &'static str,
    trait_name: Option<String>,
}

/// What a request's dispatch runs.
pub enum RequestPlan {
    /// A declared external input of the trait.
    Input { trait_name: String },
    /// The event to the trait the request names.
    Targeted { trait_name: String, delivery: Option<DeliveryRecord> },
    /// A mount batch: the seeds asked for, those the session has not already seeded, those of them this server answers,
    /// and the rows it restored.
    Mount { seeds: Vec<MountSeed>, unseeded: Vec<MountSeed>, answered: Vec<MountSeed>, restored_rows: ValueMap, owed: std::collections::HashSet<String> },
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
    /// The traits this request addressed, when an outside caller posted it.
    pub(crate) posted_to: Option<Arc<[String]>>,
    /// The admitted session, held for the run's life: a scratch session's frames go when it drops.
    _admitted: RequestSession,
    op: Option<OpId>,
    /// Its client's next request opens when the run ends.
    _next: Option<NextRequest>,
}

/// The door a request comes in by when it is opened later ([`RuntimeKernel::open_request_later`]).
pub struct RequestDoor {
    /// The turn it is opened in, which carries who asked.
    pub turn: Box<dyn for<'k> FnOnce(&'k RuntimeKernel) -> crate::kernel::Turn<'k> + Send>,
    pub op: Option<OpId>,
    /// Its run is stepped by a `.lolo` leg, message by message, until the leg ends.
    pub leg: bool,
}

impl RequestRun {
    /// Keep `next` until the run ends when it is not yet in its session's mailbox once posted: a route mount posts its
    /// seeds after what it announces has settled (EXEC-SEED-7), a leg its steps one by one. Else hand it back.
    pub(crate) fn keep_next(&mut self, next: NextRequest, leg: bool) -> Option<NextRequest> {
        if leg || matches!(self.plan, RequestPlan::Mount { .. }) {
            self._next = Some(next);
            return None;
        }
        Some(next)
    }

    /// The operation the request belongs to, which the turn that steps the run enters ([`crate::kernel::Turn::enter_op`]);
    /// `None` while nobody reads hops.
    pub fn op(&self) -> Option<OpId> {
        self.op
    }

    /// What the turn that steps this run is told of its caller ([`crate::kernel::Turn::posted_to`]).
    pub fn posted_to(&self) -> Option<Arc<[String]>> {
        self.posted_to.clone()
    }

    /// The client's session the request runs in; `None` for a running step's own dispatch and a scratch one.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The session the request's run steps in: the client's, or the scratch one it was given; `None` leaves it where it was posted.
    pub fn runs_in(&self) -> Option<&str> {
        match &self._admitted {
            RequestSession::Scratch(entry) => entry.scratch_id(),
            _ => self.session(),
        }
    }

    /// The locale the request's run enters, whatever its plan (EXEC-SEED-1); `None` leaves it to the session and program.
    pub fn locale(&self) -> Option<&str> {
        self.request.locale.as_deref()
    }

    /// The admission the run holds, for a host that queues the run behind a process a parked dispatch holds.
    pub fn admitted(&self) -> &RequestSession {
        &self._admitted
    }
}

/// A request answered before any dispatch, or opened to run.
pub enum Opened {
    Answered(Box<EventResponse>),
    Run(Box<RequestRun>),
}

/// What a `.lolo` kernel's leg is begun for.
pub enum LegSource<'a> {
    /// A held tick, with the rows the host answered its [`RuntimeKernel::tick_rows_ask`] with, or why it could not.
    Tick { trait_name: &'a str, tick: &'a str, listed: Result<Vec<Arc<Value>>, String> },
    /// A held completion.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    Completion(&'a crate::os_host::completion::ParkedCompletion),
    /// An opened events request.
    Request(&'a RequestRun),
}

/// The run a `.lolo` kernel steps and the held states it starts from.
#[derive(Debug, Clone)]
pub struct LegRecord {
    pub run: Value,
    pub states: Value,
}

impl LegRecord {
    fn of<const N: usize>(run: [(&'static str, Value); N], states: BTreeMap<String, String>) -> Self {
        let states = ValueMap::from_iter(states.into_iter().map(|(key, state)| (key.into(), Value::from(state))));
        Self { run: Value::record(run), states: Value::object(states) }
    }
}

impl RuntimeKernel {
    /// Whether the keyed ask `host_key` of `trait_name` was a program step's: the deferred record, else the parked
    /// context of an ask whose completion came before its flight resumed, read only under a key that names the trait.
    pub(crate) fn completion_is_programs(&self, trait_name: &str, host_key: &str) -> bool {
        self.deferred_ask_is_programs(trait_name, host_key)
            || (crate::resumable::host_call_parts(host_key).is_some_and(|([_, asker, _], _)| asker == trait_name)
                && self.session_lives.ask_identities.read().get(host_key).is_some_and(|asked| asked.program_step()))
    }

    /// Whether a keyless call of `trait_name` is the program's ([`super::viewer_scope::step_authority_of`]), for the
    /// dispatch that asked: what `posted_to` it serves, and whether it was admitted as the program's.
    pub(crate) fn keyless_call_is_programs(&self, trait_name: &str, programs_dispatch: bool, posted_to: Option<&Arc<[String]>>) -> bool {
        let declared = self.program().trait_definitions.get(trait_name).and_then(|def| def.declared_step_owner());
        super::viewer_scope::step_authority_of(posted_to, Some(trait_name), declared, programs_dispatch)
    }

    /// The browser-run seeds the browser posted with the state it stepped them from, because their step owes this host
    /// (EXEC-DIST-2).
    pub(super) fn owed_mount_seeds(&self, seeds: &[MountSeed], traits: Option<&[crate::effects::response::TraitFrom]>) -> Vec<crate::effects::response::TraitFrom> {
        traits
            .into_iter()
            .flatten()
            .filter(|t| seeds.iter().any(|seed| seed.r#trait == t.r#trait))
            .filter(|t| self.browser_placed(&t.r#trait))
            .cloned()
            .collect()
    }

    /// The seeds of `unseeded` a server answers: a declared trait's, unless the browser keeps its mount (EXEC-ENDPOINT-3a).
    pub(super) fn answered_mount_seeds(&self, unseeded: &[MountSeed], owed: &std::collections::HashSet<String>) -> Vec<MountSeed> {
        let left = self.mount_seeds_left_to_browser(owed);
        let declared = &self.program().trait_definitions;
        unseeded.iter().filter(|seed| declared.contains_key(&seed.r#trait) && !left.contains(&seed.r#trait)).cloned().collect()
    }

    /// The `{ run, states }` of a `.lolo` kernel's leg. A tick refused here is handed back to the clock.
    pub fn leg_record(&self, source: LegSource<'_>) -> Result<LegRecord, RequestFailure> {
        match source {
            LegSource::Tick { trait_name, tick, listed } => {
                self.tick_leg(trait_name, tick, listed).inspect_err(|_| self.tick_handed_back(trait_name, tick))
            }
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            LegSource::Completion(parked) => self.completion_leg(parked),
            LegSource::Request(run) => self.request_leg(run),
        }
    }

    fn leg_traits_beside(&self, trait_name: &str) -> Result<Vec<String>, RequestFailure> {
        let orbital = self.orbital_of_trait(trait_name).ok_or_else(|| RequestFailure::no_orbital(trait_name))?;
        self.get_orbital(&orbital).map(|detail| detail.traits).ok_or_else(|| RequestFailure::no_orbital(&orbital))
    }

    fn tick_leg(&self, trait_name: &str, tick: &str, listed: Result<Vec<Arc<Value>>, String>) -> Result<LegRecord, RequestFailure> {
        let failed = |message: String| {
            RequestFailure::refused(Refusal::EVENT_PROCESSING_ERROR, format!("program/dispatch: tick {tick} of {trait_name}: {message}"))
        };
        let rows = listed.map_err(failed)?;
        let traits = self.leg_traits_beside(trait_name)?;
        let turn = self.program_turn();
        let singleton = crate::process_result::RUNTIME_SINGLETON;
        let covered = self.tick_rows(trait_name, singleton, &rows).map_err(failed)?;
        let mut states: BTreeMap<String, String> = turn.held_states(&traits, Some(singleton)).into_iter().collect();
        for row in covered.iter().filter(|row| row.entity_id.as_ref() == Some(&row.state_entity)) {
            if let Some(state) = turn.held_states(&[trait_name.to_string()], Some(&row.state_entity)).remove(trait_name) {
                states.insert(format!("{trait_name}#{}", row.state_entity), state);
            }
        }
        // EXEC-TICK-5: the one firing of a `[runtime]` singleton covers no row, which a `.lolo` kernel's item names `""`.
        let rows: Vec<String> = covered.into_iter().map(|row| row.entity_id.unwrap_or_default()).collect();
        Ok(LegRecord::of(
            [
                ("kind", Value::from("tick")),
                ("trait", Value::from(trait_name.to_string())),
                ("tick", Value::from(tick.to_string())),
                ("rows", Value::from(rows)),
                ("entityId", Value::from(singleton)),
            ],
            states,
        ))
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn completion_leg(&self, parked: &crate::os_host::completion::ParkedCompletion) -> Result<LegRecord, RequestFailure> {
        let traits = self.leg_traits_beside(&parked.site.trait_name)?;
        let states = self.requester_turn(&parked.requester).held_states(&traits, Some(&parked.site.entity_id));
        Ok(LegRecord::of(
            [
                ("kind", Value::from("completion")),
                ("trait", Value::from(parked.site.trait_name.clone())),
                ("event", Value::from(parked.event.clone())),
                ("payload", parked.payload.clone()),
                ("entityId", Value::from(parked.site.entity_id.clone())),
                ("failure", Value::from(parked.site.emit.failure.clone().filter(|failure| !parked.failed && *failure != parked.event))),
                ("key", Value::from(crate::resumable::program_call_key(&parked.key))),
            ],
            states.into_iter().collect(),
        ))
    }

    fn request_leg(&self, run: &RequestRun) -> Result<LegRecord, RequestFailure> {
        if run.session().is_none() {
            return Err(RequestFailure::refused(Refusal::INVALID_REQUEST, "program/dispatch: a .lolo leg names its client (clientId)"));
        }
        let request = &run.request;
        let traits = self.get_orbital(&run.orbital).map(|detail| detail.traits).ok_or_else(|| RequestFailure::no_orbital(&run.orbital))?;
        let states: BTreeMap<String, String> =
            self.host_turn(run.runs_in()).held_states(&traits, Some(&run.entity_id)).into_iter().collect();
        let entity_id = Value::from(run.entity_id.clone());
        let payload = run.payload.clone();
        Ok(match &run.plan {
            RequestPlan::Targeted { delivery, .. } if delivery.is_some() || request.dispatch_log.is_some() => {
                return Err(RequestFailure::of("UNSUPPORTED", 400, "program/dispatch: a leg continuing a delivered dispatch does not run on the .lolo kernel yet"))
            }
            RequestPlan::Input { trait_name } | RequestPlan::Targeted { trait_name, .. } => LegRecord::of(
                [
                    ("kind", Value::from("targeted")),
                    ("trait", Value::from(trait_name.clone())),
                    ("event", Value::from(request.event.clone())),
                    ("payload", payload),
                    ("entityId", entity_id),
                ],
                states,
            ),
            RequestPlan::Mount { answered, .. } => {
                let seeds: Vec<Value> = answered
                    .iter()
                    .map(|seed| Value::record([("trait", Value::from(seed.r#trait.clone())), ("event", Value::from(seed.event.as_str()))]))
                    .collect();
                LegRecord::of(
                    [
                        ("kind", Value::from("mount")),
                        ("seeds", Value::from(seeds)),
                        ("route", Value::from(request.route.clone())),
                        ("payload", payload),
                        ("entityId", entity_id),
                    ],
                    states,
                )
            }
            RequestPlan::Discover { handlers, .. } => LegRecord::of(
                [
                    ("kind", Value::from("discover")),
                    ("traits", Value::from(handlers.clone())),
                    ("event", Value::from(request.event.clone())),
                    ("payload", payload),
                    ("entityId", entity_id),
                ],
                states,
            ),
        })
    }
}

/// An events request as `program/dispatch`'s payload and options name it: the one reading every host uses. A refusal
/// is the reason, which a host answers as `INVALID_REQUEST`.
pub struct RequestAsk {
    pub orbital: String,
    pub request: EventRequest,
    pub caller: RequestCaller,
    pub stream: bool,
    pub framed: bool,
}

impl RequestAsk {
    pub fn read(payload: &orbital_core_base::value::Value, options: &orbital_core_base::value::ValueMap) -> Result<Self, String> {
        let json = |key: &str| options.get(key).map(orbital_core_base::json_value::value_to_json);
        let text = |key: &str| json(key).and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string));
        let flag = |key: &str| -> Result<bool, String> {
            match json(key) {
                None | Some(serde_json::Value::Null) => Ok(false),
                Some(serde_json::Value::Bool(stated)) => Ok(stated),
                Some(_) => Err(format!("program/dispatch: the {key} option is a boolean")),
            }
        };
        let (wire, stream, framed) = (flag("wire")?, flag("stream")?, flag("framed")?);
        let request = EventRequest::from_dispatch(orbital_core_base::json_value::value_to_json(payload), json)?;
        let Some(orbital) = text("orbital") else {
            return Err("program/dispatch: an event request names its orbital".to_string());
        };
        let client = match json("client") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Bool(stated)) => Some(stated),
            Some(_) => return Err("program/dispatch: the client option is a boolean".to_string()),
        };
        let caller = RequestCaller { wire, input: flag("input")?, client };
        Ok(Self { orbital, request, caller, stream, framed })
    }
}

/// The options of a `program/live` ask: none stated, or a record. Anything else is refused, never read as none.
pub fn live_ask_options(args: &[orbital_core_base::value::Value]) -> Result<orbital_core_base::value::ValueMap, String> {
    match args.first() {
        None => Ok(orbital_core_base::value::ValueMap::new()),
        Some(orbital_core_base::value::Value::Object(options)) => Ok(options.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        Some(_) => Err("program/live: the options are a record".to_string()),
    }
}

/// A `program/resolve-rows` as asked: the reference, not yet read, and the client session it names.
pub struct RowSetAsk<'a> {
    reference: &'a orbital_core_base::value::Value,
    pub client: Option<String>,
}

/// Why a `program/resolve-rows` ask is refused, with the refusal it is answered with when it has one.
pub type RowSetRefused = (String, Option<Refusal>);

impl<'a> RowSetAsk<'a> {
    pub fn read(args: &'a [orbital_core_base::value::Value]) -> Result<Self, RowSetRefused> {
        use orbital_core_base::value::Value;
        let (reference, options) = match args {
            [reference] => (reference, None),
            [reference, Value::Object(options)] => (reference, Some(options)),
            _ => return Err(("program/resolve-rows: the host is asked for a row-set reference and optionally `{ clientId }`".to_string(), None)),
        };
        let mut client = None;
        for (name, value) in options.into_iter().flat_map(|options| options.iter()) {
            match (name.as_str(), value) {
                ("clientId", Value::String(id)) if !id.is_empty() => client = Some(id.to_string()),
                _ => return Err(("program/resolve-rows: the only option is `clientId`, a non-empty session id".to_string(), Some(Refusal::INVALID_REQUEST))),
            }
        }
        Ok(Self { reference, client })
    }

    /// The row-set reference; a host reads it after the client's session is admitted.
    pub fn reference(&self) -> Result<orbital_core_base::row_set::RowSetRef, RowSetRefused> {
        orbital_core_base::json_value::from_json_value(&orbital_core_base::json_value::value_to_json(self.reference))
            .map_err(|e| (format!("program/resolve-rows: not a row-set reference: {e}"), Some(Refusal::INVALID_REQUEST)))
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
    /// caller's channel, carried state, `$UNMOUNT`), the session's admission, the pages' access to every trait the request
    /// names, the mount record, the frames the client asks for, the carried states and rows, the payload check, and the plan. A request that fails before the
    /// orbital is known leaves no session and no mount behind.
    pub fn open_request(&self, orbital: &str, request: &EventRequest, caller: RequestCaller) -> Result<Opened, RequestFailure> {
        // A turn already in an operation (a step's own dispatch, a stream item, a completion) keeps it.
        let op = self.thread_op().or_else(|| self.kernel().root_op());
        let began = self.kernel().hop_clock();
        // The run the door builds is the request's own work: it is built inside the request's operation.
        let entered = op.filter(|_| self.thread_op().is_none()).map(|op| self.enter_op(op));
        // The page whose line decided is kept only while someone reads hops.
        let mut decided = None;
        let mut why = None;
        let opened = self.open_request_in(op, orbital, request, caller, began.is_some().then_some(&mut decided), began.is_some().then_some(&mut why));
        drop(entered);
        if let Some(began) = began {
            self.door_hop(op, began, request, &opened, decided.as_ref(), why.as_ref());
        }
        opened
    }

    /// The door's hop for one request: run, answered at the door, or refused, with the refusal's code, and the page
    /// line that decided when one did.
    fn door_hop(&self, op: Option<OpId>, began: u64, request: &EventRequest, opened: &Result<Opened, RequestFailure>, decided: Option<&DoorPage>, why: Option<&DoorWhy>) {
        use super::hop::{HopFacts, HopKind, HopOutcome, HopProcess, HopProcessKind, HopReason};
        let rejection = match opened {
            Ok(Opened::Answered(answer)) if !answer.success => answer.rejections.as_deref().and_then(<[_]>::first),
            _ => None,
        };
        let code = rejection.map(|rejection| rejection.code.as_str());
        let (outcome, name) = match opened {
            Ok(Opened::Run(_)) => (HopOutcome::Ok, None),
            Ok(Opened::Answered(answer)) if answer.success => (HopOutcome::Ok, None),
            Ok(Opened::Answered(_)) => (HopOutcome::Refused, code.or(why.map(|why| why.code))),
            Err(failure) => (HopOutcome::Refused, Some(failure.code)),
        };
        // The door is before any process: the kind says whose request it is, and it carries no process mark.
        let kind = if request.client_id.is_some() { HopProcessKind::Session } else { HopProcessKind::Program };
        let process = HopProcess { kind, ordinal: 0 };
        let reason = (outcome == HopOutcome::Refused).then_some(HopReason::RequestRefused);
        // A request's strings are a client's: one is named only when the program declares it.
        let (trait_name, event) = match opened {
            Ok(Opened::Run(run)) => {
                let program = self.program();
                let declares = |name: &str| {
                    program.trait_definitions.get(name).is_some_and(|definition| {
                        let machine = &definition.state_machine;
                        machine.transitions.iter().any(|arm| arm.event == request.event)
                            || machine.events.iter().flatten().any(|declared| declared.key == request.event)
                    })
                };
                let target = request.target_trait.as_deref();
                let declared = match (target, &run.plan) {
                    (Some(name), _) => declares(name),
                    (None, RequestPlan::Discover { handlers, .. }) => handlers.iter().any(|name| declares(name)),
                    (None, RequestPlan::Mount { seeds, .. }) => seeds.iter().any(|seed| declares(&seed.r#trait)),
                    (None, _) => false,
                };
                (target.filter(|_| declared), declared.then_some(request.event.as_str()))
            }
            // A refused request names the trait it was refused for, when the program declares it. Its event stays the
            // client's text and is not written.
            _ => {
                let refused = rejection.and_then(|rejection| rejection.trait_name.as_deref()).or_else(|| why.and_then(|why| why.trait_name.as_deref()));
                let declared = refused.filter(|name| self.kernel().program().trait_definitions.contains_key(*name));
                (decided.and_then(|decided| decided.barred.as_deref()).or(declared), None)
            }
        };
        // The browser chooses this text: only its own shape, `<boot in hex>:<number>`, is ever written into a hop.
        let client_ref = request.client_ref.as_deref().filter(|text| {
            text.split_once(':').is_some_and(|(boot, n)| {
                (1..=16).contains(&boot.len()) && boot.bytes().all(|b| b.is_ascii_hexdigit()) && (1..=20).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit())
            })
        });
        // The page line that admitted or refused the request is what decided at the door; with none, the transition
        // line the request names.
        let declared_by = match decided {
            Some(decided) => {
                let kind = if decided.page.states_access() { super::hop::DeclaredKind::PageAccess } else { super::hop::DeclaredKind::PagePlacement };
                super::hop::DeclaredByRef { kind, page: Some(decided.page.name()), trait_name, event, ..Default::default() }
            }
            None => trait_name.filter(|_| matches!(opened, Ok(Opened::Run(_)))).map_or_else(Default::default, |t| super::hop::DeclaredByRef { kind: super::hop::DeclaredKind::Transition, trait_name: Some(t), event, ..Default::default() }),
        };
        let facts = HopFacts { trait_name, event, name, client_ref, t_in_ns: Some(began), t_out_ns: Some(super::hop::now_ns()), outcome, reason, declared_by, ..Default::default() };
        self.kernel().hop_of(HopKind::Door, op, process, facts);
    }

    fn open_request_in(&self, op: Option<OpId>, orbital: &str, request: &EventRequest, caller: RequestCaller, mut decided: Option<&mut Option<DoorPage>>, mut why: Option<&mut Option<DoorWhy>>) -> Result<Opened, RequestFailure> {
        let mut note_why = |code: &'static str| {
            if let Some(why) = why.as_deref_mut() {
                *why = Some(DoorWhy { code, trait_name: None });
            }
        };
        let route = || {
            self.load_orbital(orbital).map_err(|e| RequestFailure::of("EVENT_PROCESSING_ERROR", 500, e.to_string()))?;
            self.kernel().get_orbital(orbital).ok_or_else(|| RequestFailure::of("ORBITAL_NOT_FOUND", 404, format!("Orbital not found: {orbital}")))
        };
        let routed = if caller.input { None } else { Some(route()?) };
        if let Some(refused) = self.kernel().refusal(orbital, request, caller.channel()) {
            let locale = refused.rejections.as_ref().and_then(|r| r.first()).is_some_and(|r| r.code == TransitionRejectionCode::LocaleNotDeclared);
            return match locale {
                true => Err(RequestFailure::of("LOCALE_NOT_DECLARED", 400, refused.error.unwrap_or_default())),
                false => Ok(Opened::Answered(Box::new(refused))),
            };
        }
        if let Some(released) = self.kernel().release_request(orbital, request) {
            if !released.success {
                note_why("UNMOUNT_UNNAMED");
            }
            return Ok(Opened::Answered(Box::new(released)));
        }
        let detail = match routed {
            Some(detail) => detail,
            None => route()?,
        };
        if let Some(refusal) = request.payload.as_ref().and_then(super::awaiting_sidecar_refusal) {
            note_why("AWAITING_SIDECAR");
            return Ok(Opened::Answered(Box::new(EventResponse::error(refusal))));
        }
        let admitted = self.admit_or_refuse(request.client_id.as_deref(), RuntimeKernel::request_mounts(request), caller.wire)?;
        let (restored, session) = match &admitted {
            RequestSession::Client { restored, active } => (restored.clone(), Some(active.session().to_string())),
            _ => (Default::default(), None),
        };
        // Carried states and rows are seeded where the run steps.
        let _in_session = match &admitted {
            RequestSession::Scratch(entry) => entry.scratch_id(),
            _ => session.as_deref(),
        }
        .map(|session| self.enter_session(session));
        if caller.channel() == crate::effects::response::RequestChannel::Client {
            if let Some(refused) = self.unmountable_start(orbital, request) {
                if let Some(decided) = decided.as_deref_mut() {
                    let barred = refused.rejections.iter().flatten().find_map(|rejection| rejection.trait_name.as_deref());
                    if let Some((barred, PageGate::Barred(page))) = barred.map(|barred| (barred, self.page_gate(barred))) {
                        *decided = Some(DoorPage { page, barred: Some(barred.to_string()) });
                    }
                }
                return Ok(Opened::Answered(Box::new(refused)));
            }
        }
        use crate::effects::response::RequestChannel;
        let outside = matches!(caller.channel(), RequestChannel::Client | RequestChannel::ClientInput);
        if outside {
            if let Some(refused) = self.barred_request(request, decided.as_deref_mut()) {
                return Ok(Opened::Answered(Box::new(refused)));
            }
        }
        // Recorded once the request is judged: a refused one leaves no mount behind, and a denied page mounts nothing.
        self.record_request_mount(orbital, request);
        if let Some(answer) = self.answer_frames_since(request) {
            if !answer.success {
                note_why("FRAMES_GONE");
            }
            return Ok(Opened::Answered(Box::new(answer)));
        }
        if caller.input && request.target_trait.is_none() {
            return Err(RequestFailure::of("NO_TRAIT", 400, "program/dispatch: an input request names its trait"));
        }
        let payload = self.request_payload(request, request.payload.clone().unwrap_or(Value::Null));
        let entity_id = self.seed_carried_request(request).unwrap_or_else(|| RUNTIME_SINGLETON.to_string());
        let mut rejected = |targets: &[(&str, &str)]| {
            let refusal = self.kernel().payload_rejection(targets.iter().copied(), &payload)?;
            self.kernel().refusals.note(super::refusals::RefusalKind::EntryPayload);
            if let Some(why) = why.as_deref_mut() {
                let failed = targets.iter().find(|target| self.kernel().payload_rejection([**target], &payload).is_some());
                *why = Some(DoorWhy { code: "ENTRY_PAYLOAD", trait_name: failed.map(|(name, _)| name.to_string()) });
            }
            Some(EventResponse::error(refusal))
        };
        let plan = if caller.input {
            let trait_name = request.target_trait.clone().unwrap_or_default();
            if let Some(rejected) = rejected(&[(trait_name.as_str(), request.event.as_str())]) {
                return Ok(Opened::Answered(Box::new(rejected)));
            }
            RequestPlan::Input { trait_name }
        } else if let Some(seeds) = request.mount_batch().filter(|seeds| !seeds.is_empty()) {
            let targets: Vec<(&str, &str)> = seeds.iter().map(|seed| (seed.r#trait.as_str(), seed.event.as_str())).collect();
            if let Some(rejected) = rejected(&targets) {
                return Ok(Opened::Answered(Box::new(rejected)));
            }
            let plan = self.prepare_mount(&restored, seeds, request.traits.as_deref(), request.entity_by_trait.as_ref(), Some(&entity_id));
            let answered = self.kernel().answered_mount_seeds(&plan.unseeded, &plan.owed);
            RequestPlan::Mount { seeds: seeds.to_vec(), unseeded: plan.unseeded, answered, restored_rows: plan.restored_rows, owed: plan.owed }
        } else if request.mount_batch().is_some() {
            RequestPlan::Mount { seeds: Vec::new(), unseeded: Vec::new(), answered: Vec::new(), restored_rows: ValueMap::new(), owed: std::collections::HashSet::new() }
        } else if let Some(trait_name) = request.target_trait.clone() {
            if !self.program().trait_definitions.contains_key(&trait_name) {
                let refusal = orbital_core_base::failure::Refusal::TRAIT_NOT_FOUND;
                return Err(RequestFailure::of(refusal.code, refusal.status, format!("Trait not found: {trait_name}")));
            }
            let delivery = request.delivery.clone().map(|delivery| delivery.resolved(request.payload.as_ref()));
            // A posted delivery a `with` listen hears is checked by its owner, on what that mapping makes (EXEC-QUEUE-3).
            let mapped_there = delivery.as_ref().is_some_and(|record| self.posted_maps(&trait_name, &request.event, record));
            if let Some(rejected) = (!mapped_there).then(|| rejected(&[(trait_name.as_str(), request.event.as_str())])).flatten() {
                return Ok(Opened::Answered(Box::new(rejected)));
            }
            RequestPlan::Targeted { trait_name, delivery }
        } else {
            let handlers = match request.traits.as_ref() {
                Some(declared) => declared.iter().map(|carried| carried.r#trait.clone()).collect(),
                None => self.discover_handlers(&detail.traits, Some(&entity_id), &request.event),
            };
            let held = self.held_states(&detail.traits, Some(&entity_id));
            let targets: Vec<(&str, &str)> = handlers.iter().map(|handler| (handler.as_str(), request.event.as_str())).collect();
            if let Some(rejected) = rejected(&targets) {
                return Ok(Opened::Answered(Box::new(rejected)));
            }
            RequestPlan::Discover { handlers, held }
        };
        let mut addressed: Vec<String> = match &plan {
            RequestPlan::Input { trait_name } | RequestPlan::Targeted { trait_name, .. } => vec![trait_name.clone()],
            RequestPlan::Mount { seeds, .. } => seeds.iter().map(|seed| seed.r#trait.clone()).collect(),
            RequestPlan::Discover { handlers, .. } => handlers.clone(),
        };
        // The handlers the kernel found for an event that named no trait are judged as a named one is: the request is
        // refused naming the trait, a handler is never dropped silently.
        if let (true, RequestPlan::Discover { handlers, .. }) = (outside, &plan) {
            if let Some(refused) = self.barred_at_door(&request.event, handlers.iter().map(String::as_str), None, decided.as_deref_mut()) {
                return Ok(Opened::Answered(Box::new(refused)));
            }
        }
        // A mount a page's line admitted names the one page it opened.
        if let (true, RequestPlan::Mount { seeds, .. }, Some(decided)) = (caller.channel() == RequestChannel::Client, &plan, decided) {
            *decided = self.mounted_page(request.route.as_deref(), seeds.iter().map(|seed| seed.r#trait.as_str())).map(|page| DoorPage { page, barred: None });
        }
        // An inbound hook event is an outside caller's, whatever door carried it (EXEC-INBOUND-1).
        // Its mark is added to the outer outside request's, never put in its place.
        if !outside {
            let program = self.program();
            addressed.retain(|named| program.inbound_only_trait(orbital, Some(named), &request.event).is_some());
            if let Some(inherited) = self.thread_posted_to().filter(|_| !addressed.is_empty()) {
                addressed.extend(inherited.iter().cloned());
            }
        }
        let posted_to = (outside || !addressed.is_empty()).then(|| Arc::<[String]>::from(addressed));
        Ok(Opened::Run(Box::new(RequestRun { orbital: orbital.to_string(), request: request.clone(), entity_id, payload, plan, session, posted_to, _admitted: admitted, op, _next: None })))
    }

    /// The refusal of an outside `request` that names a trait this viewer may not reach. Every trait it names, to step it,
    /// to mount it, to tick it or to seed it, is judged before any of that is recorded or run (EXEC-ENDPOINT-6).
    fn barred_request(&self, request: &EventRequest, decided: Option<&mut Option<DoorPage>>) -> Option<EventResponse> {
        let named = request.target_trait.as_deref().into_iter()
            .chain(request.mount.iter().flatten().map(|seed| seed.r#trait.as_str()))
            .chain(request.run_tick.as_ref().map(|tick| tick.trait_name.as_str()))
            .chain(request.traits.iter().flatten().map(|carried| carried.r#trait.as_str()))
            .chain(request.entity_by_trait.iter().flat_map(|rows| rows.keys().map(|name| name.as_str())));
        let sole = request.target_trait.as_deref().filter(|_| request.mount_batch().is_none());
        self.barred_at_door(&request.event, named, sole, decided)
    }

    /// [`Self::barred_request`] for a client's request into a guest, whose door reports no page.
    pub(super) fn barred_guest_request(&self, request: &EventRequest) -> Option<EventResponse> {
        self.barred_request(request, None)
    }

    /// A client reaches only a trait some page this viewer may open binds: the pages' access lines decide
    /// (EXEC-ENDPOINT-6). Answers the refusal of the first of `named` no such page binds. `sole` is the one trait whose
    /// admitting page the door names.
    fn barred_at_door<'a>(&self, event: &str, named: impl Iterator<Item = &'a str>, sole: Option<&str>, mut decided: Option<&mut Option<DoorPage>>) -> Option<EventResponse> {
        for name in named {
            match self.page_gate(name) {
                PageGate::Barred(page) => {
                    if let Some(decided) = decided.as_deref_mut() {
                        *decided = Some(DoorPage { page, barred: Some(name.to_string()) });
                    }
                    return Some(EventResponse::refused(
                        TransitionRejectionCode::NotClientSendable,
                        name,
                        event,
                        format!("{name}.{event}: no page this viewer may open mounts {name}, so a client cannot send to it"),
                    ));
                }
                PageGate::Admitted(page) if sole == Some(name) => {
                    if let Some(decided) = decided.as_deref_mut() {
                        *decided = Some(DoorPage { page, barred: None });
                    }
                }
                PageGate::Admitted(_) | PageGate::Unbound => {}
            }
        }
        None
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
                    Some((self.kernel().trait_frame_key(trait_name), FrameWrite::Fields(row.as_object()?.clone())))
                }));
                self.seal_frames(&mut response, writes);
                self.restate_states(&mut response, outcomes);
                (response, Some(seed_trait).filter(|trait_name| !trait_name.is_empty()))
            }
            RequestPlan::Discover { handlers, held } => {
                let held_now = self.held_states(&held.keys().cloned().collect::<Vec<_>>(), entity);
                let mut response = EventResponse::from_discovery(outcomes, handlers, event, held_now);
                self.seal_outcomes(&mut response, outcomes, entity, false);
                (response, None)
            }
        };
        if let Some(seed_trait) = seed_trait {
            self.echo_held_states(&mut response, seed_trait, entity);
        }
        self.kernel().stamp_hops(&mut response, outcomes);
        self.withhold_hidden(&mut response, outcomes, entity);
        self.kernel().stamp_emitted_sources(&mut response);
        response
    }

    /// The whole orbital's held states under `states` (`EventResponse.states` is the whole-orbital snapshot): every trait
    /// of the orbital `seed_trait` belongs to, at its current state or its initial one while nothing has touched it; the
    /// states the response already names stay.
    pub fn echo_held_states(&self, response: &mut EventResponse, seed_trait: &str, entity_id: Option<&str>) {
        let Some(detail) = self.kernel().orbital_of_trait(seed_trait).and_then(|orbital| self.kernel().get_orbital(&orbital)) else {
            return;
        };
        for (name, state) in self.held_states(&detail.traits, entity_id) {
            response.states.entry(name).or_insert(state);
        }
    }
}
