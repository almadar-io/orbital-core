//! A dispatch into a guest, hosted or not.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::kernel::session_grant::Act;
use crate::kernel::viewer_dispatch::RunContext;

/// Run `event` with `payload` to each of `targets` in the guest `session`, its asks answered in `scope`, and answer
/// `done` with what it moved, painted and emitted: the host side of a guest dispatch. No thread waits on it.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) fn run_session_later(
    session: &GuestSession,
    ask: SessionAsk<'_>,
    asked: &crate::kernel::Answering,
    scope: Arc<dyn AskScope>,
    done: super::guest_hosting::GuestLegDone,
) {
    let SessionAsk { targets, event, payload, row, leg, reply } = ask;
    // Run off the asking turn, the guest's work logs under its own tags.
    let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
    // A guest over its own rows resolves its grants against this process's directories, placed by a message of the
    // guest's own; its environment and command lookup stay the ones fixed at open.
    #[cfg(feature = "std")]
    if session.source.is_some() {
        in_guest(&session.kernel, |turn| {
            let held = turn.kernel().os_anchors();
            turn.kernel().set_os_anchors(orbital_core_base::os_grants::OsAnchors { env: held.env, tools: held.tools, ..orbital_core_base::os_grants::OsAnchors::of_process() })
        });
    }
    if let Some(leg) = leg {
        return serve_leg_later(session, payload, leg, done);
    }
    let io = |message: String| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, message);
    // The kernel's completion sink holds a reply wait and asks for the dispatch alone.
    if reply.is_some() {
        return done(Err(io("program/dispatch: a reply is waited for only on a call the kernel's completion sink holds".to_string())));
    }
    let seed_trait = targets.first().cloned().unwrap_or_default();
    if let Some(host) = &session.host {
        return HostedDispatch {
            session: session.clone(),
            host: Arc::clone(host),
            targets: targets.iter().cloned().collect(),
            row: row.map(str::to_string),
            event: event.to_string(),
            payload: payload.clone(),
            seed_trait,
            outcomes: Vec::new(),
        }
        .step(owed(done));
    }
    // `session.host_viewer` was fixed where the dispatch was asked; the run's steps are that viewer's.
    GuestRun {
        session: session.clone(),
        viewer: None,
        named_identity: None,
        targets: GuestTargets::Named(targets.to_vec()),
        pending: VecDeque::new(),
        seed_trait,
        row: row.map(str::to_string),
        seed: None,
        event: event.to_string(),
        payload: payload.clone(),
        locale: None,
        cost: false,
        ask: GuestAsk::Dispatch,
        request: None,
        now: None,
        outcomes: Vec::new(),
        admitted: None,
        program: session.program,
        host: Some(HostScope { answering: asked.clone(), scope }),
    }
    .step(done)
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl HostedDispatch {
    fn step(mut self, done: super::guest_hosting::GuestLegDone) {
        let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
        let Some(trait_name) = self.targets.pop_front() else {
            return deliver_answer(&self.session.kernel, moved_answer(&self.session, None, None, &self.outcomes, &self.seed_trait, &self.event), done);
        };
        let host = Arc::clone(&self.host);
        let self_op = self.session.op;
        let (row, event, payload, viewer, program) = (self.row.clone(), self.event.clone(), self.payload.clone(), self.session.host_viewer.clone(), self.session.program);
        let ran: super::guest_hosting::DispatchDone = Box::new(move |ran| match ran {
            Ok(ran) => {
                self.outcomes.extend(ran);
                self.step(done)
            }
            Err(e) => done(Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, format!("program/dispatch: {e}")))),
        });
        host.dispatch_later(super::guest_hosting::GuestDispatch { trait_name: &trait_name, row: row.as_deref(), event: &event, payload, viewer: viewer.as_ref(), cost: false, program, op: self_op, done: ran });
    }
}

/// What the dispatch of `event` into `session` moved, painted and emitted.
fn moved_answer(session: &GuestSession, held: Option<&Arc<crate::kernel::identity_session::RunIdentity>>, viewer: Option<&str>, outcomes: &[(String, ProcessEventResult)], seed_trait: &str, event: &str) -> Result<DraftedAnswer, AgentPortFailure> {
    let embedded = session.route.read().embedded.clone();
    let orbitals = painter_orbitals(&session.kernel, outcomes);
    let ran_as = RanAs::Session { entered: session.host_viewer.as_ref().filter(|_| viewer.is_none()), held, session: viewer };
    draft_answer(&session.kernel, &orbitals, &embedded, Stepped { outcomes, seed_trait, event, ran_as }, AnswerContext::default())
}

impl GuestRun {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn hosted(&self) -> bool {
        self.host.is_some()
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn hosted(&self) -> bool {
        false
    }

    fn step(self, done: super::guest_hosting::GuestLegDone) {
        self.then(Self::enter, owed(done));
    }

    /// `next` in a turn of the guest's program process.
    fn then(self, next: for<'k> fn(Self, &crate::kernel::Turn<'k>, super::guest_hosting::GuestLegDone), done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        in_guest(&guest, move |turn| {
            let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
            next(self, turn, done)
        });
    }

    fn enter(mut self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        let targets = match std::mem::replace(&mut self.targets, GuestTargets::Handling) {
            GuestTargets::Named(targets) => targets,
            GuestTargets::Handling => match turn.traits_handling(&self.event) {
                Ok(targets) => targets,
                Err(refused) => return done(Err(guest_failed(refused))),
            },
        };
        self.seed_trait = targets.first().cloned().unwrap_or_default();
        if let (GuestAsk::Request(page), Some(client)) = (&self.ask, self.viewer.as_deref()) {
            match guest_event_request(client, &targets, &self.event, &self.payload, self.row.as_deref(), page.clone()) {
                Ok(mut request) => {
                    request.locale = self.locale.clone();
                    self.request = Some(request);
                }
                Err(refused) => return done(Err(guest_failed(refused))),
            }
        }
        if matches!(self.ask, GuestAsk::End) && !targets.is_empty() {
            return done(Err(guest_failed(failure("program/dispatch: a session's end names no event: address it \"\""))));
        }
        // A mount of a session whose end was asked waits for that end, as a session's own end does.
        let ending = match (&self.ask, &self.request, self.viewer.as_deref()) {
            (GuestAsk::End, _, Some(client)) => Some(client.to_string()),
            (_, Some(request), Some(client)) if RuntimeKernel::request_mounts(request) && turn.kernel().session_lives.end_asked(client) => Some(client.to_string()),
            _ => None,
        };
        if matches!(self.ask, GuestAsk::Dispatch) {
            self.pending = targets.into();
        }
        match ending {
            Some(client) => {
                turn.kernel().bind_session_ends();
                turn.kernel().end_session_then(&client, Box::new(move |_| self.then(Self::admit, done)));
            }
            None => self.admit(turn, done),
        }
    }

    fn admit(self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        match self.request {
            Some(_) => self.post_admit(true, done),
            None => self.advance(turn, done),
        }
    }

    /// Admission is a message of the viewer's own process; an end asked since is parked on there while `may_park`, which
    /// an end that did not run clears.
    fn post_admit(mut self, may_park: bool, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let viewer = self.viewer.clone();
        in_owner(&guest, viewer.as_deref(), move |admitting| {
            let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
            let Some(request) = &self.request else {
                return self.then(Self::advance, done);
            };
            let ending = self.viewer.clone().filter(|client| may_park && RuntimeKernel::request_mounts(request) && admitting.kernel().session_lives.end_asked(client));
            if let Some(client) = ending {
                admitting.kernel().bind_session_ends();
                return admitting.kernel().end_session_then(&client, Box::new(move |ran| self.post_admit(ran, done)));
            }
            match admit_guest_request(admitting, request) {
                Ok(admitted) => {
                    self.admitted = Some(admitted);
                    self.then(Self::advance, done);
                }
                Err(refused) => done(Err(guest_failed(refused))),
            }
        });
    }

    /// Post the next dispatch this run owes, or answer when none is left.
    fn advance(mut self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let viewer = self.viewer.clone();
        if self.named_identity.is_none() {
            self.named_identity = viewer.as_deref().map(|name| guest.run_start_identity(Some(name)));
        }
        let posting = turn.carrying(guest.turn(Arc::new(RunContext::unit(viewer.clone(), None, None, false, false).with_op(self.session.op))));
        let _stamp = self.now.map(|now| posting.hold_stamp(now));
        if let Some(request) = self.request.take() {
            return self.post_request(turn, &posting, request, done);
        }
        let Some(trait_name) = self.pending.pop_front() else {
            let guest = Arc::clone(&self.session.kernel);
            return deliver_answer(&guest, self.answer(), done);
        };
        let (start_trait, start_row, start_event, payload) = (trait_name.clone(), self.row.clone(), self.event.clone(), self.payload.clone());
        let start = DispatchStart::event(start_trait, start_event, move |turn, trait_name, event| turn.start_dispatch(&trait_name, start_row.as_deref(), &event, payload, None, None));
        // `program/step`'s seed: the frame is restored in the turn that steps it, and stays. An unknown trait gets none.
        let start = match self.seed.take() {
            Some(seed) => {
                let (seeded_trait, seeded_row) = (trait_name.clone(), self.row.clone());
                start.around(move |turn, run| {
                    turn.load_trait(&seeded_trait)?;
                    turn.kernel().initial_state_of(&seeded_trait)?;
                    let held = turn.snapshot_trait(&seeded_trait, seeded_row.as_deref());
                    let seeded = crate::step_replay::seeded_snapshot(held, None, Some(&seed)).map_err(crate::kernel::KernelError::Internal)?;
                    turn.restore_trait(&seeded_trait, seeded_row.as_deref(), seeded);
                    run(turn)
                })
            }
            None => start,
        };
        let start = if self.cost { super::viewer_dispatch::measured_start(start) } else { start };
        let start = if self.program {
            start.around(|turn, run| {
                let _program_step = turn.enter_program_step(true);
                run(turn)
            })
        } else {
            start
        };
        // The one door of a visitor's step (EXEC-FIELD-3): a run naming no guest session steps as its `host_viewer`.
        let start = match self.session.host_viewer.clone().filter(|_| viewer.is_none()) {
            Some(as_viewer) => start.around(move |turn, run| {
                let _as_viewer = turn.enter_host_viewer(&as_viewer);
                run(turn)
            }),
            None => start,
        };
        let unscoped = |start: DispatchStart| post_to_guest(&posting, viewer.as_deref(), self.row.as_deref().map(|row| (trait_name.as_str(), row)), start, None, self.locale.as_deref());
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let reply = match &self.host {
            Some(host) => post_to_guest(
                &turn.carrying(guest.turn(Arc::new(RunContext::default().with_op(self.session.op)))).answering(&host.answering),
                None,
                None,
                start,
                Some(Arc::clone(&host.scope)),
                None,
            ),
            None => unscoped(start),
        };
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let reply = unscoped(start);
        reply.when_ready(move |ran| self.arrived(ran, done));
    }

    /// An admitted request run in its session as a host runs it: with the payload the host's request runs with
    /// (`request_payload`, EXEC-DIST-18), a mount through the route mount, anything else to its target.
    fn post_request(
        self,
        turn: &crate::kernel::Turn<'_>,
        posting: &crate::kernel::Turn<'_>,
        request: crate::effects::response::EventRequest,
        done: super::guest_hosting::GuestLegDone,
    ) {
        let payload = posting.request_payload(&request, self.payload.clone());
        let reply = match (request.mount.as_ref(), request.target_trait.as_ref()) {
            (Some(seeds), _) if !seeds.is_empty() || request.route.is_some() => {
                let mount = super::viewer_dispatch::RouteMount {
                    route: request.route.clone(),
                    crumb: request.crumb.clone(),
                    seeds: seeds.clone(),
                    owed: posting.kernel().owed_mount_seeds(seeds, request.traits.as_deref()).into_iter().map(|t| t.r#trait).collect(),
                    entity_id: None,
                    payload,
                    locale: request.locale.clone(),
                    viewer: None,
                };
                self.session.kernel.post_route_mount(posting, mount, request.client_id.clone(), None, PostTo::Guest { calls_back: false })
            }
            (Some(_), _) | (None, None) => return self.advance(turn, done),
            (None, Some(target)) => {
                let (start_trait, start_row, start_event) = (target.clone(), request.entity_id.clone(), request.event.clone());
                let start = DispatchStart::event(start_trait, start_event, move |turn, trait_name, event| turn.start_dispatch(&trait_name, start_row.as_deref(), &event, payload, None, None));
                post_to_guest(
                    posting,
                    request.client_id.as_deref(),
                    request.entity_id.as_deref().map(|row| (target.as_str(), row)),
                    start,
                    None,
                    request.locale.as_deref(),
                )
            }
        };
        reply.when_ready(move |ran| self.arrived(ran, done));
    }

    /// A posted dispatch landed: the run goes on in a turn of its own. A refused keyed delivery also answers its reason
    /// as data (`errors`), apart from the envelope id its text names.
    fn arrived(mut self, ran: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        in_guest(&guest, move |turn| {
            let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
            match ran {
                Ok(outcomes) => {
                    self.outcomes.extend(outcomes);
                    self.advance(turn, done);
                }
                Err(error) => done(Err(match self.hosted() {
                    true => crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, format!("program/dispatch: {error}")),
                    false => crate::effects::executor::SubstrateFailure {
                        message: format!("program/dispatch: {error}"),
                        errors: match &error {
                            crate::resumable::DispatchError::Kernel(refused) => refused.key_issue().into_iter().collect(),
                            _ => Vec::new(),
                        },
                    },
                })),
            }
        });
    }

    fn answer(self) -> Result<DraftedAnswer, AgentPortFailure> {
        let mut drafted = moved_answer(&self.session, self.named_identity.as_ref(), self.viewer.as_deref(), &self.outcomes, &self.seed_trait, &self.event)?;
        if let Some(name) = self.viewer {
            let sessions = vec![Some(name); self.outcomes.len()];
            stamp_owners(&mut drafted.answer, &self.session.kernel.outcome_owners_in(&self.outcomes, Some(&sessions), &[0]), &sessions, true);
        }
        Ok(drafted)
    }
}

/// The events request a host receives when `client` sends this one.
fn guest_event_request(
    client: &str,
    targets: &[String],
    event: &str,
    payload: &Value,
    row: Option<&str>,
    page: RequestPage,
) -> Result<crate::effects::response::EventRequest, AgentPortFailure> {
    let RequestPage { route, crumb, mount } = page;
    let target_trait = match (targets, &mount) {
        ([target], None) => Some(target.clone()),
        ([], Some(_)) => None,
        _ => return Err(failure("program/dispatch: a request is `Trait.EVENT`, or the address \"\" with its `mount`")),
    };
    Ok(crate::effects::response::EventRequest {
        event: event.to_string(),
        payload: Some(payload.clone()),
        entity_id: row.map(str::to_string),
        target_trait,
        client_id: Some(client.to_string()),
        route,
        crumb,
        mount,
        ..Default::default()
    })
}

/// Admit `request` into its session as a host admits one (EXEC-DIST-19): a mount sets the session up or revives it, is
/// judged as a client's request is (EXEC-ENDPOINT-6) and then recorded in the mount ledger; any other request to a session
/// this guest never set up, or that ended, is refused `SESSION_ENDED`. The reason of a refusal is also given as data.
fn admit_guest_request(guest: &crate::kernel::Turn<'_>, request: &crate::effects::response::EventRequest) -> Result<crate::kernel::RequestSession, AgentPortFailure> {
    let admitted = guest
        .admit_or_refuse(request.client_id.as_deref(), RuntimeKernel::request_mounts(request), false)
        .map_err(|refused| AgentPortFailure {
            error: format!("program/dispatch: {}: {}", refused.code, refused.message),
            errors: vec![Value::record([
                ("code", Value::string(refused.code)),
                ("status", Value::Int(i64::from(refused.status))),
                ("trait", Value::string(request.target_trait.clone().unwrap_or_default())),
                ("event", Value::string(request.event.clone())),
            ])],
        })?;
    let _in_session = match &admitted {
        crate::kernel::RequestSession::Client { active, .. } => Some(guest.enter_session(active.session())),
        _ => None,
    };
    if let Some(barred) = guest.barred_guest_request(request) {
        let rejections = barred.rejections.unwrap_or_default();
        return Err(AgentPortFailure {
            error: format!("program/dispatch: {}", barred.error.unwrap_or_default()),
            errors: rejections.iter().map(orbital_core_base::value_serialize::to_value).collect::<Result<_, _>>().map_err(|e| failure(format!("program/dispatch: {e}")))?,
        });
    }
    let named = request.mount.iter().flatten().map(|seed| seed.r#trait.as_str()).chain(request.target_trait.as_deref()).next();
    let orbital = named
        .and_then(|name| guest.kernel().orbital_of_trait(name))
        .or_else(|| guest.page_of_mount(request).and_then(|page| page.orbital));
    if let Some(orbital) = orbital {
        guest.record_request_mount(&orbital, request);
    }
    Ok(admitted)
}

impl RuntimeKernel {
    /// A server-run trait that a browser-run trait of `route`'s page listens to (EXEC-DIST-9): such a page posts its
    /// mount though it owes the server no seed.
    pub(crate) fn route_heard_server_emitter(&self, route: &str) -> Result<Option<String>, String> {
        let page = self.program_turn().page_circuit(None, Some(route))?;
        let program = self.program();
        let facts = self.browser_facts();
        let heard = |emitter: &str| {
            let source = orbital_core_base::bus_event::BusEventSource {
                orbital: self.orbital_of_trait(emitter),
                ..orbital_core_base::bus_event::BusEventSource::from_trait(emitter)
            };
            program.trait_definitions.get(emitter).and_then(|def| def.emits.as_ref()).is_some_and(|contracts| {
                contracts.iter().any(|contract| {
                    program.listeners.any_matching(&contract.event, &source, |l| {
                        page.orbital_by_trait.contains_key(&l.trait_name) && self.listens_in_browser(&l.trait_name)
                    }) || facts.origin.pattern_listeners.get(&contract.event).is_some_and(|names| {
                        names.iter().any(|name| page.orbital_by_trait.contains_key(name) && self.listens_in_browser(name))
                    })
                })
            })
        };
        Ok(program
            .trait_definitions
            .keys()
            .filter(|name| {
                self.program_wide(name) || self.trait_dispatch_mode(name) != Some(orbital_core_base::dispatch_mode::DispatchMode::HybridClientOnly)
            })
            .filter(|name| heard(name))
            .min()
            .cloned())
    }
}

/// `options.reply` of a `program/dispatch` into a guest: `{ match, timeoutMs, events? }` ([`super::reply_wait::dispatch_reply`]). Only a keyed call may wait: an unkeyed one would hold its caller's dispatch.
fn guest_reply(
    args: &[Value],
    payload: &Value,
    keyed: bool,
) -> Result<Option<crate::resumable::GuestReply>, AgentPortFailure> {
    let Some(Value::Object(options)) = args.get(2) else {
        return Ok(None);
    };
    let reply = match options.get("reply") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(reply)) => reply,
        Some(_) => {
            return Err(failure(
                "program/dispatch: options.reply is a record { match, timeoutMs, events? }",
            ))
        }
    };
    if !keyed {
        return Err(failure("program/dispatch: a reply is waited for only on a keyed call (give the call a key and routes)"));
    }
    crate::kernel::reply_wait::dispatch_reply(reply, payload).map(Some).map_err(failure)
}

/// A split guest's server leg, answered by its host as a served events request (EXEC-CONC-7). Only a split guest takes
/// one: its viewer's kernel runs its `[client]` traits, so the host answers it as a served program's server.
/// A leg carrying `inbound` is a hook delivery, which any hosted guest takes (EXEC-INBOUND-1).
/// No thread waits on the leg (EXEC-CONC-3).
pub(crate) fn serve_leg_later(session: &GuestSession, payload: &Value, leg: &Value, done: super::guest_hosting::GuestLegDone) {
    let done = owed(done);
    if let (Value::Object(ask), Some(host)) = (leg, &session.host) {
        if ask.contains_key("inbound") {
            return host.inbound_later(ask, session.op, done);
        }
    }
    let (Some(host), true) = (&session.host, session.split) else {
        return done(Err(guest_failed(guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, "program/dispatch: an events request goes only to a guest opened with `split: true`"))));
    };
    let Value::Object(options) = leg else {
        return done(Err(guest_failed(failure("program/dispatch: a wire leg's options are a record"))));
    };
    if let Some(client) = options.get("clientId").and_then(Value::as_str).filter(|client| !client.is_empty()) {
        let mut viewer = session.viewer_client.lock();
        if viewer.as_deref() != Some(client) {
            *viewer = Some(client.into());
        }
    }
    match options.get("lolo").and_then(Value::as_str) {
        None => host.request_later(payload, options, session.op, done),
        Some("begin") => {
            let mut options = options.clone();
            options.shift_remove("lolo");
            host.begin_leg_later(payload, &options, session.op, done)
        }
        Some("settle") => match leg_option(options, "settle") {
            Ok(leg) => host.settle_leg_later(leg, Box::new(move |settled| done(settled.map_err(|e| guest_failed(failure(format!("program/dispatch: {e}"))))))),
            Err(refused) => done(Err(guest_failed(refused))),
        },
        Some(verb) => done(serve_leg_now(host.as_ref(), options, verb).map_err(guest_failed)),
    }
}

/// The `.lolo` leg verbs answered where they are asked.
fn serve_leg_now(host: &dyn super::guest_hosting::GuestHost, options: &ValueMap, verb: &str) -> Result<Value, AgentPortFailure> {
    match verb {
        "finish" => {
            let leg = leg_option(options, "finish")?;
            host.finish_leg(leg).map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
        }
        "abandon" => abandon_leg(host, options),
        other => Err(failure(format!("program/dispatch: lolo is \"begin\", \"finish\", \"settle\" or \"abandon\", not \"{other}\""))),
    }
}

/// `{ lolo: "abandon", leg, error }`: close a leg its `.lolo` kernel failed; answers `{ abandoned: true }`.
fn abandon_leg(host: &dyn crate::kernel::guest_hosting::GuestHost, options: &ValueMap) -> Result<Value, AgentPortFailure> {
    let leg = leg_option(options, "abandon")?;
    let error = options.get("error").and_then(Value::as_str).unwrap_or_default();
    host.abandon_leg(leg, error).map_err(|e| failure(format!("program/dispatch: {e}")))?;
    Ok(Value::object(ValueMap::from_iter([("abandoned".into(), Value::Bool(true))])))
}

impl RuntimeKernel {
    /// A copy of `value` for the guest `session`: data is rebuilt, an Arena handed over at `program/open` becomes the
    /// guest's handle for it, and any other sealed value (or a lambda) is refused.
    pub(super) fn copy_into(&self, session: &GuestSession, value: &Value) -> Result<Value, AgentPortFailure> {
        match value {
            Value::Sealed(_) if value.is_sealed_as("Arena") => value
                .get("id")
                .and_then(Value::as_int)
                .and_then(|id| session.arenas.iter().find(|(held, _)| *held == id))
                .map(|(_, handle)| handle.clone())
                .ok_or_else(|| {
                    guest_refusal(
                        orbital_core_base::os::OsErrorKind::Invalid,
                        "program/dispatch: an Arena crosses to a guest only when program/open handed it over in `arenas`",
                    )
                }),
            Value::Sealed(_) | Value::Lambda(_) => Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Invalid,
                format!("program/dispatch: a {} cannot cross to a guest; only data and handed-over arenas can", value.type_name()),
            )),
            Value::Array(items) => match items.as_boxed_or_empty() {
                Some(boxed) => boxed
                    .iter()
                    .map(|item| self.copy_into(session, item))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::array),
                None => Ok(value.clone()),
                },
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| Ok((key.clone(), self.copy_into(session, item)?)))
                .collect::<Result<ValueMap, AgentPortFailure>>()
                .map(Value::object),
            other => Ok(other.clone()),
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The session a guest operator names, checked against the calling orbital's grants.
    pub(in crate::kernel) fn may_name_at_guest_door(&self, op: &str, named: Option<&str>, act: Act) -> Result<(), AgentPortFailure> {
        if named.is_none() {
            return Ok(());
        }
        let (orbital, _) = self.caller_position();
        let own = self.thread_session();
        // A step with no orbital holds only the app's grants.
        let orbital = orbital.as_deref().map_or("", |name| name);
        self.kernel()
            .may_name_session(orbital, named, own.as_deref(), act)
            .map_err(|refused| guest_refusal(refused.kind, format!("{op}: {}", refused.message)))
    }

    /// Who this step begins or addresses a leg as.
    pub(in crate::kernel) fn leg_asker(&self) -> Option<Arc<str>> {
        self.thread_asker().or_else(|| self.thread_session())
    }

    /// `program/dispatch address payload { guest }`: dispatch the addressed event into the guest as its client would. The
    /// key decides the lane (EXEC-CONC-0a): unkeyed, it runs in the asking dispatch and answers what it moved, painted and
    /// emitted (in this kernel for a guest without grants, through the host for one with them; a hosted
    /// guest's is a host ask a scheduler turn parks on, answered the same); keyed, the host runs it
    /// on the guest's own lane and the answer arrives as the call site's completion event.
    pub(in crate::kernel) fn dispatch_guest(
        &self,
        args: &[Value],
        handle: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let session = self.guest(handle, "program/dispatch")?;
        let client_named = match args.get(2) {
            Some(Value::Object(options)) => options.get("clientId").and_then(Value::as_str).filter(|client| !client.is_empty()),
            _ => None,
        };
        self.may_name_at_guest_door("program/dispatch", client_named, Act::Act)?;
        let seed = self.seeded_guest_step(&session, args)?;
        if let Some(client) = &session.client {
            let work = self.kernel().client_guest_work(&session, client, args, self.thread_op())?;
            return self.guest_work("program/dispatch", args, work);
        }
        if let Some(Value::Object(options)) = args.get(2) {
            if options.contains_key("grants") {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    "program/dispatch: a guest's grants are given once, at program/open",
                ));
            }
        }
        if let Some(Value::Object(form)) = args.first() {
            if form.contains_key("ask") {
                return self.answer_guest_ask(&session, handle, form, args);
            }
            if form.contains_key("inbound") {
                let ask = orbital_core_base::agent_ports::inbound_ask(form).map_err(failure)?;
                self.may_name_at_guest_door("program/dispatch", ask.get("clientId").and_then(Value::as_str), Act::Act)?;
                let delivery = GuestDelivery { targets: GuestTargets::Named(Vec::new()), event: "", payload: Value::Null, row: None, leg: Some(Value::object(ask)), seed: None };
                return self.run_in_guest(&session, handle, delivery, args);
            }
        }
        // A `.lolo` leg's begin and finish name the leg or held completion they open or answer, not an address.
        if let Some(options) = lolo_leg_options(args) {
            if options.contains_key("session") {
                return Err(failure("program/dispatch: a leg names its client (clientId), not a session"));
            }
            // Every verb on an open plain leg is its beginner's (EXEC-CONC-7).
            if let Some(leg) = options.get("leg").and_then(Value::as_str) {
                session.plain_legs.admit(leg, self.leg_asker().as_deref()).map_err(failure)?;
                if options.get("lolo").and_then(Value::as_str) == Some("abandon") {
                    session.plain_legs.close(leg);
                }
            }
            if options.get("plain").and_then(Value::as_bool) == Some(true) {
                return self.plain_leg(&session, args, options);
            }
            let mut leg = options.clone();
            leg.shift_remove("guest");
            let given = program_payload(args)?;
            let payload = self.kernel().copy_into(&session, &given)?;
            return self.serve_leg_parked(&session, payload, Value::object(leg), args);
        }
        let (named, event) = guest_address(args)?;
        // A bare event goes to every guest trait whose current state handles it, as a bridged event did.
        let targets = match named {
            Some(trait_name) => GuestTargets::Named(vec![trait_name.to_string()]),
            None => GuestTargets::Handling,
        };
        let given =
            program_payload(args)?;
        let payload = self.kernel().copy_into(&session, &given)?;
        // An events request's `wire` picks its shape.
        let leg = events_request_options(args).map(|options| {
            let mut leg = options.clone();
            leg.shift_remove("guest");
            Value::object(leg)
        });
        let row = guest_row(args)?;
        self.run_in_guest(&session, handle, GuestDelivery { targets, event, payload, row, leg, seed }, args)
    }

    /// The `entity` seed of a dispatch into `session`, a guest this caller opened: it writes a trait's frame past the
    /// entity's write rules, so it needs the guest spawn grant, and only the one unkeyed step of a named trait in a guest
    /// run by this kernel takes it. Anywhere else it is refused, never passed over.
    fn seeded_guest_step(&self, session: &GuestSession, args: &[Value]) -> Result<Option<EntitySeed>, AgentPortFailure> {
        let cross = |given: &Value| {
            refuse_awaiting_sidecar(given)?;
            self.kernel().copy_into(session, given)
        };
        let Some((seed, options)) = entity_seed(args, cross)? else { return Ok(None) };
        self.may_spawn_guest("program/dispatch")?;
        let other_form = lolo_leg_options(args).is_some()
            || events_request_options(args).is_some()
            || options.session.is_some()
            || options.request == Some(true);
        let named = matches!(args.first(), Some(Value::String(_))) && guest_address(args)?.0.is_some();
        if other_form || !named || self.step_io().keyed_call() || session.client.is_some() || session.host.is_some() || session.grants.is_some() {
            return Err(invalid("program/dispatch: `entity` seeds one unkeyed step of a named trait (`Trait.EVENT`) in a guest with no host and no grants"));
        }
        Ok(Some(seed))
    }

    /// A plain guest dispatch run by a `.lolo` kernel: `lolo: "begin"` opens it as a leg on the guest's host for the
    /// address's targets, `lolo: "finish", leg` answers what its steps did as the plain dispatch answers.
    fn plain_leg(&self, session: &GuestSession, args: &[Value], options: &ValueMap) -> Result<Value, AgentPortFailure> {
        let Some(host) = &session.host else {
            return Err(failure("program/dispatch: a plain .lolo leg runs on a guest with a host of its own"));
        };
        match options.get("lolo").and_then(Value::as_str) {
            Some("begin") => {
                let (named, event) = guest_address(args)?;
                let named = named.map(|trait_name| vec![trait_name.to_string()]);
                let given = program_payload(args)?;
                let payload = self.kernel().copy_into(session, &given)?;
                let row = guest_row(args)?;
                let (host, guest, event) = (Arc::clone(host), Arc::clone(&session.kernel), event.to_string());
                let asker = self.guest_run_viewer(session.opener_session.as_deref());
                let asked_op = self.thread_op();
                let (legs, began) = (session.plain_legs.clone(), self.leg_asker());
                self.guest_work(
                    "program/dispatch",
                    args,
                    Box::new(move |done| {
                        let done = owed(done);
                        in_guest(&guest, move |turn| {
                            let viewer = asker.map(|asker| turn.fixed_viewer(&asker));
                            match named.map_or_else(|| turn.traits_handling(&event), Ok) {
                                Ok(targets) => done(host.begin_plain(&targets, &event, payload, row.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON), asked_op).and_then(|begun| {
                                    let leg = begun.get("leg").and_then(Value::as_str).ok_or_else(|| {
                                        crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: a begun plain leg names no leg")
                                    })?;
                                    legs.open(leg, began, viewer);
                                    Ok(begun)
                                })),
                                Err(refused) => done(Err(guest_failed(refused))),
                            }
                        });
                    }),
                )
            }
            Some("finish") => {
                let leg = leg_option(options, "finish")?;
                let (host, session, asker, leg) = (Arc::clone(host), session.clone(), self.leg_asker(), leg.to_string());
                // All of it in the guest work, which runs once: the asking step replays after it parks.
                self.guest_work(
                    "program/dispatch",
                    args,
                    Box::new(move |done| {
                        let done = owed(done);
                        let guest = Arc::clone(&session.kernel);
                        in_guest(&guest, move |_| {
                            let drafted = (|| -> Result<DraftedAnswer, AgentPortFailure> {
                                let viewer = session.plain_legs.admit(&leg, asker.as_deref()).map_err(failure)?;
                                let Some(viewer) = viewer else { return Err(failure(format!("program/dispatch: no open plain leg {leg}"))) };
                                let (outcomes, targets, event) = host.finish_plain(&leg).map_err(failure)?;
                                let Some(seed_trait) = targets.first() else { return Err(failure(format!("program/dispatch: leg {leg} names no trait"))) };
                                session.plain_legs.close(&leg);
                                let embedded = session.route.read().embedded.clone();
                                let orbitals = painter_orbitals(&session.kernel, &outcomes);
                                draft_answer(&session.kernel, &orbitals, &embedded, Stepped { outcomes: &outcomes, seed_trait, event: &event, ran_as: RanAs::Session { entered: viewer.as_ref(), held: None, session: None } }, AnswerContext::default())
                            })();
                            deliver_answer(&session.kernel, drafted, done);
                        });
                    }),
                )
            }
            Some("abandon") => abandon_leg(host.as_ref(), options),
            other => Err(failure(format!("program/dispatch: a plain leg's lolo is \"begin\", \"finish\" or \"abandon\", not {other:?}"))),
        }
    }

    /// `program/dispatch { ask, answer | refuse } { guest }`: return a host's answer to a client ask the guest made, as a
    /// browser host returns it (EXEC-DIST-13): the ask's success or failure route fires on the trait that asked.
    /// `refuse` is an opener with no viewer to ask: the failure route fires with kind `unavailable`.
    fn answer_guest_ask(
        &self,
        session: &GuestSession,
        handle: &Value,
        form: &ValueMap,
        args: &[Value],
    ) -> Result<Value, AgentPortFailure> {
        use orbital_core_base::host_ask::{answer, route, RelayedAnswer, RelayedAsk};
        let text = |name: &str| form.get(name).and_then(Value::as_str);
        let ask: RelayedAsk = text("ask")
            .ok_or_else(|| failure("program/dispatch: ask is the text a guest answer carried"))
            .and_then(|t| {
                from_json_str(t).map_err(|e| {
                    failure(format!(
                        "program/dispatch: the ask is not one a guest wrote: {e}"
                    ))
                })
            })?;
        let outcome = match (text("answer"), text("refuse")) {
            (Some(given), None) => answer(given)
                .map_err(failure)?
                .refuse_unprovided(crate::resumable::unprovided_message),
            (None, Some(reason)) => RelayedAnswer::Refused {
                error: reason.to_string(),
                kind: orbital_core_base::failure::FailureKind::Unavailable.as_str().to_string(),
            },
            _ => {
                return Err(failure(
                    "program/dispatch: an ask is returned with exactly one of answer or refuse",
                ))
            }
        };
        let row = ask
            .completion
            .as_ref()
            .and_then(|c| c.entity_id.clone())
            .filter(|row| !row.is_empty());
        let Some((event, payload)) = route(&ask, &outcome) else {
            return idle_answer(&session.kernel, &session.route.read().embedded.clone(), AnswerContext::default());
        };
        let target = ask.completion.map(|c| c.trait_name).unwrap_or_default();
        let payload = self.kernel().copy_into(session, &payload)?;
        refuse_awaiting_sidecar(&payload)?;
        self.run_in_guest(session, handle, GuestDelivery { targets: GuestTargets::Named(vec![target]), event: &event, payload, row, leg: None, seed: None }, args)
    }

    /// A leg answered in the asking dispatch is guest work the opener's turn parks on (EXEC-CONC-2), answered once the guest's
    /// dispatch lands with no thread waiting on it (G-ORBITAL-CORE-366): the guest's own waits
    /// (a mount lineage, a child's reply) run where the host answers the ask, never on the opener's scheduler thread.
    fn serve_leg_parked(&self, session: &GuestSession, payload: Value, leg: Value, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let mut session = session.clone();
        session.op = self.thread_op();
        self.guest_work("program/dispatch", args, Box::new(move |done| serve_leg_later(&session, &payload, &leg, done)))
    }

    /// Dispatch `event` to `targets` in the guest as its client would, on the lane the call's key decides.
    fn run_in_guest(
        &self,
        session: &GuestSession,
        handle: &Value,
        delivery: GuestDelivery<'_>,
        args: &[Value],
    ) -> Result<Value, AgentPortFailure> {
        let GuestDelivery { targets, event, payload, row, leg, seed } = delivery;
        let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
        // Who this run's steps are, fixed where the dispatch is asked, hosted or not (EXEC-FIELD-3).
        let asker = self.guest_run_viewer(session.opener_session.as_deref());
        let viewer = session_option(args.get(2), "program/dispatch")?;
        // Naming a client session makes the dispatch that client's request.
        let program = viewer.is_none() && self.step_holds_authority();
        let carried = GuestSession { host_viewer: asker.map(|asker| session.kernel.program_turn().fixed_viewer(&asker)), program, op: self.thread_op(), ..session.clone() };
        let session = &carried;
        let guest = &session.kernel;
        let keyed = self.step_io().keyed_call();
        let reply = guest_reply(args, &payload, keyed)?;
        if viewer.is_some() && (keyed || session.grants.is_some() || session.host.is_some() || leg.is_some()) {
            return Err(failure(
                "program/dispatch: session names the client session an unkeyed dispatch into a guest with no host runs in",
            ));
        }
        self.may_name_at_guest_door("program/dispatch", viewer.as_deref(), Act::Act)?;
        // The opener's own messages reach the guest in the order it sends them; only a client's kernel numbers its requests.
        if viewer.is_some() && matches!(args.get(2), Some(Value::Object(options)) if options.get("order").is_some_and(|order| *order != Value::Null)) {
            return Err(failure("program/dispatch: `order` is a wire request's, given by the client kernel that made it: a dispatch naming a `session` has none"));
        }
        let parks = !keyed && session.host.is_some() && viewer.is_none() && leg.is_none();
        if keyed || parks || session.grants.is_some() {
            if keyed {
                self.may_spawn_guest("program/dispatch")?;
            }
            let name = guest_handle(handle, "program/dispatch")?;
            let grants = session.grants.clone().unwrap_or_default();
            let targets = match targets {
                GuestTargets::Named(targets) => targets,
                GuestTargets::Handling => self.handling_in_guest(guest, event, args)?,
            };
            return self
                .step_io()
                .guest(crate::resumable::GuestDispatch { guest: name.to_string(), kernel: crate::resumable::GuestKernel(Some(session.clone())), targets, event: event.to_string(), payload, row, grants, leg, reply, call: args.to_vec() })
                .map(|answer| answer.unwrap_or(Value::Null))
                .map_err(|refused| AgentPortFailure {
                    error: refused.message,
                    errors: refused.errors,
                });
        }
        if let Some(leg) = leg {
            return self.serve_leg_parked(session, payload, leg, args);
        }
        let cost = match args.get(2) {
            Some(Value::Object(options)) => match options.get("cost") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(cost)) => *cost,
                Some(_) => return Err(failure("program/dispatch: options.cost must be a boolean")),
            },
            _ => false,
        };
        let asked = guest_ask(args.get(2), viewer.as_deref())?;
        // EXEC-SEED-1: a step the viewer's session asks of a guest reads the locale the viewer's run carries, when the guest declares it.
        let viewer_locale = self.stamp_locale().filter(|locale| viewer.is_some() && guest.locale_refusal(Some(locale)).is_none());
        // Every dispatch into a hosted guest left above (parked, keyed, a leg, or refused for its session).
        let run = GuestRun {
            session: session.clone(),
            viewer: viewer.map(Arc::from),
            named_identity: None,
            targets,
            pending: VecDeque::new(),
            seed_trait: String::new(),
            row,
            seed,
            event: event.to_string(),
            payload,
            locale: viewer_locale,
            cost,
            ask: asked,
            request: None,
            now: self.guest_now(false),
            outcomes: Vec::new(),
            admitted: None,
            program,
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            host: None,
        };
        self.guest_work("program/dispatch", args, Box::new(move |done| run.step(done)))
    }

    /// `traits_handling` of `event` as `guest`'s own turn reads it; the asking turn parks on it.
    fn handling_in_guest(&self, guest: &Arc<RuntimeKernel>, event: &str, args: &[Value]) -> Result<Vec<String>, AgentPortFailure> {
        let (guest, event) = (Arc::clone(guest), event.to_string());
        let answered = self.guest_work(
            "program/dispatch",
            args,
            Box::new(move |done| {
                let done = owed(done);
                in_guest(&guest, move |turn| {
                    let handling = turn.traits_handling(&event);
                    done(handling.map(|names| Value::array(names.into_iter().map(Value::string).collect::<Vec<_>>())).map_err(guest_failed))
                });
            }),
        )?;
        let unnamed = || failure("program/dispatch: the guest answered no list of traits");
        let Value::Array(names) = answered else {
            return Err(unnamed());
        };
        let names = names.view().iter().map(|name| name.as_str().map(str::to_string).ok_or_else(unnamed)).collect();
        names
    }

    /// The registered traits whose current state handles `event`, in name order.
    fn traits_handling(&self, event: &str) -> Result<Vec<String>, AgentPortFailure> {
        let definitions: Vec<(
            String,
            Arc<orbital_core_base::schema::types::TraitDefinition>,
        )> = self
            .kernel().program()
            .trait_definitions
            .iter()
            .map(|(name, def)| (name.clone(), Arc::clone(def)))
            .collect();
        let mut out = Vec::new();
        for (name, def) in definitions {
            let state = self
                .current_state_of(&name, Some(super::RUNTIME_SINGLETON))
                .ok_or_else(|| failure(format!("trait {name} has no initial state")))?;
            if def.state_machine.transitions.iter().any(|t| t.event == event && t.from.matches(&state)) {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }
}
