//! Inbound deliveries (EXEC-INBOUND-1). A host carries `{name, headers, rawBody}` from
//! `/api/hooks/<name>`; the kernel owns what it means: whether the name is served, the payload the
//! handler event is delivered with, the dispatch, and the HTTP answer read off the handler's own
//! emit of its `answers` event.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;
use crate::process_result::ProcessEventResult;
use crate::resumable::{DispatchError, DispatchOutcomes, Progress};
use orbital_core_base::inbound::{
    answer_of, cascade_capped, credential_unset, dispatch_failed, find_inbound, inbound_payload,
    inbound_end_answer, inbound_unanswered_after, unknown_hook, InboundAnswer, InboundEnd, InboundRoute,
};

impl RuntimeKernel {
    /// The handler exactly one registered program declares for `name`, else the answer for a hook not served.
    pub fn inbound_route(&self, name: &str) -> Result<InboundRoute, InboundAnswer> {
        let program = self.program();
        let mut serving = program.schemas.values().filter_map(|schema| find_inbound(schema, name).ok());
        match (serving.next(), serving.next()) {
            (Some(route), None) => Ok(route),
            _ => Err(unknown_hook(name)),
        }
    }

    /// The credential a route's `verifies` names, as the host holds it: `Ok(None)` when the route verifies
    /// nothing. A route that verifies a credential the host holds no value for is refused with 401
    /// ([`credential_unset`]); a lookup that fails is the answer.
    pub fn inbound_credential(
        route: &InboundRoute,
        secrets: &dyn crate::secret_source::SecretSource,
    ) -> Result<Option<String>, InboundAnswer> {
        let Some(v) = &route.verifies else {
            return Ok(None);
        };
        match secrets.secret(&v.credential).map_err(|message| dispatch_failed(&message))? {
            Some(value) if !value.is_empty() => Ok(Some(value)),
            _ => Err(credential_unset(&v.credential)),
        }
    }

    /// A delivery run straight through, for a blocking host: the delivery's whole answer.
    pub fn deliver_inbound<'a>(
        &self,
        name: &str,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
        secrets: &dyn crate::secret_source::SecretSource,
    ) -> InboundAnswer {
        let route = match self.inbound_route(name) {
            Ok(route) => route,
            Err(refused) => return refused,
        };
        let credential = match Self::inbound_credential(&route, secrets) {
            Ok(credential) => credential,
            Err(failed) => return failed,
        };
        let payload = inbound_payload(&route, headers, raw_body, credential.as_deref());
        let visitor = self.enter_scratch_session();
        let turn = self.host_turn(visitor.scratch_id()).posted_to(Some([route.trait_name.clone()].into()));
        #[cfg(feature = "std")]
        let lineage = Arc::new(super::mount_barrier::MountLineage::default());
        #[cfg(feature = "std")]
        let _chain = turn.in_lineage(Some(Arc::clone(&lineage)));
        let dispatched = turn.dispatch(&route.trait_name, None, &route.event, payload);
        #[cfg(feature = "std")]
        end_when_settled(&lineage, visitor);
        match dispatched {
            Ok(outcomes) => Self::inbound_answer(&route, &outcomes),
            Err(error) => dispatch_failed(&error.to_string()),
        }
    }

    /// The trait that handles `event` as an inbound hook in `orbital`, when a client-facing route's request
    /// names it. The route refuses such a request (`TransitionRejectionCode::InboundOnlyEvent`): only
    /// `deliver_inbound` / `start_inbound` deliver an inbound event.
    pub fn inbound_only_trait(
        &self,
        orbital: &str,
        trait_name: Option<&str>,
        event: &str,
    ) -> Option<String> {
        self.program().inbound_only_trait(orbital, trait_name, event).map(str::to_string)
    }

    /// Whether a delivery's outcomes settle it: the handler trait emitted the answer event or one of its effects failed.
    /// A delivery that did neither waits for a later dispatch its keyed completions cause ([`Self::inbound_late_answer`]).
    /// A dispatch the step cap cut also settles it: the answer it owed can no longer come ([`Self::inbound_cut`]).
    pub fn inbound_answered(route: &InboundRoute, outcomes: &DispatchOutcomes) -> bool {
        Self::inbound_late_answer(route, outcomes).is_some()
            || outcomes.iter().any(|(trait_name, result)| {
                *trait_name == route.trait_name && result.failure.is_some()
            })
    }

    /// The cap answer for a dispatch of the handler trait that `CROSS_TRAIT_CASCADE_CAP` cut before it answered.
    fn inbound_cut(route: &InboundRoute, outcomes: &[(String, ProcessEventResult)]) -> Option<InboundAnswer> {
        if !outcomes
            .iter()
            .any(|(trait_name, _)| *trait_name == route.trait_name)
        {
            return None;
        }
        outcomes
            .iter()
            .find_map(|(_, result)| result.cascade_cut.as_ref())
            .map(|cut| cascade_capped(cut.cap, &cut.trait_name, &cut.event))
    }

    /// The answer a later dispatch of the handler trait carries: present only when that dispatch emitted the route's
    /// answer event (a handler whose keyed I/O completes after the delivering dispatch answers then).
    pub fn inbound_late_answer(
        route: &InboundRoute,
        outcomes: &[(String, ProcessEventResult)],
    ) -> Option<InboundAnswer> {
        let emitted = outcomes.iter().filter(|(trait_name, _)| *trait_name == route.trait_name).any(|(_, result)| {
            result.effect_results.iter().any(|run| {
                matches!((&run.effect, &run.outcome), (Effect::Emit { event, .. }, outcome) if *event == route.answer && !matches!(outcome, EffectOutcome::Failed))
            })
        });
        if emitted {
            return Some(Self::inbound_answer(route, outcomes));
        }
        Self::inbound_cut(route, outcomes)
    }

    /// What went wrong in a whole cascade: the effect failure of every trait the dispatch ran (not only the handler's
    /// own) and the step-cap cut, each named by its trait. A delivery the cascade left unanswered carries these, since
    /// a sibling trait's failed effect is a per-trait rejection no other trait can observe (EXEC-STEP-7).
    pub fn cascade_failures(outcomes: &[(String, ProcessEventResult)]) -> Vec<String> {
        let mut out = Vec::new();
        for (trait_name, result) in outcomes {
            if let Some(message) = &result.failure {
                out.push(format!("{trait_name}: {message}"));
            }
            if let Some(cut) = &result.cascade_cut {
                out.push(format!("{}: {}", trait_name, cut.message()));
            }
        }
        out
    }

    /// The wait for `route`'s answer, registered before the delivering dispatch starts: every dispatch end of the delivery's
    /// own chain, and every tick's run, offers its emits to it (`observe_dispatch`). The delivering dispatch is
    /// begun in [`InboundWait::lineage`], and everything it causes (keyed asks, stream items, queued program dispatches)
    /// holds a ticket of it.
    #[cfg(feature = "std")]
    pub fn await_inbound(&self, route: &InboundRoute) -> InboundWait {
        let lineage = Arc::new(super::mount_barrier::MountLineage::default());
        let (waiter, enrolled) = self.await_inbound_reply(route, Arc::clone(&lineage));
        let pool = Arc::downgrade(&self.owners);
        InboundWait { waiter, lineage, pool, wake: self.host_wake(), _enrolled: enrolled }
    }

    /// The answer a finished delivery produced: the first emit (one that did not fail; a kernel with no event bus reports it `NoOp`) of the route's answer event
    /// among the handler trait's outcomes. With none, the first effect failure of the handler is the
    /// answer's message; a dispatch that neither answered nor failed is `inbound-unanswered`.
    pub fn inbound_answer(route: &InboundRoute, outcomes: &[(String, ProcessEventResult)]) -> InboundAnswer {
        let own = || {
            outcomes
                .iter()
                .filter(|(trait_name, _)| *trait_name == route.trait_name)
                .map(|(_, result)| result)
        };
        let emits = own()
            .flat_map(|result| &result.effect_results)
            .filter_map(|run| match (&run.effect, &run.outcome) {
                (Effect::Emit { event, payload }, outcome)
                    if !matches!(outcome, EffectOutcome::Failed) =>
                {
                    Some((event.as_str(), payload))
                }
                _ => None,
            });
        let answer = answer_of(route, emits.clone());
        if emits.clone().any(|(event, _)| event == route.answer) {
            return answer;
        }
        match own().find_map(|result| result.failure.as_deref()) {
            Some(message) => dispatch_failed(message),
            None => Self::inbound_cut(route, outcomes).unwrap_or_else(|| {
                let failures = Self::cascade_failures(outcomes);
                if failures.is_empty() {
                    answer
                } else {
                    inbound_unanswered_after(&route.trait_name, &route.event, &failures)
                }
            }),
        }
    }
}

/// One delivery's wait for its answer ([`RuntimeKernel::await_inbound`]).
#[cfg(feature = "std")]
pub struct InboundWait {
    waiter: Arc<super::reply_wait::InboundWaiter>,
    lineage: Arc<super::mount_barrier::MountLineage>,
    pool: std::sync::Weak<super::owners::OwnerPool>,
    wake: Arc<super::deadlines::HostWake>,
    _enrolled: super::reply_wait::Enrolled,
}

impl RuntimeKernel {
    /// Where a delivery naming `session` runs: in that session's process when its handler runs per session, else
    /// (a boot trait) in the program's process working for that session's viewer ([`crate::kernel::Turn::start_inbound_as_session`]).
    pub fn inbound_session<'s>(&self, route: &InboundRoute, session: Option<&'s str>) -> Option<&'s str> {
        session.filter(|_| !self.program_wide(&route.trait_name))
    }
}

impl crate::kernel::Turn<'_> {
    /// Deliver a request that names no session: the signed-out visitor's dispatch, in a throwaway session that lives
    /// until the delivery's chain settles, in the delivery chain this turn steps in (EXEC-INBOUND-1).
    pub(crate) fn start_inbound<'a>(
        &self,
        route: &InboundRoute,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
        credential: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let visitor = self.kernel().enter_scratch_session();
        let session = visitor.scratch_id().map(Arc::<str>::from);
        let context = self.thread_context().stepping_as(session, None, self.thread_detached());
        #[cfg(feature = "std")]
        let lineage = context.lineage().cloned().unwrap_or_default();
        #[cfg(feature = "std")]
        let context = Arc::new(context.in_lineage(Some(Arc::clone(&lineage))));
        #[cfg(feature = "std")]
        let starting = lineage.ticket();
        let progress = self.sibling(context).start_inbound_in_session(route, headers, raw_body, credential);
        #[cfg(feature = "std")]
        {
            end_when_settled(&lineage, visitor);
            drop(starting);
        }
        progress
    }

    /// [`Self::start_inbound`] for a delivery its session's own process runs ([`RuntimeKernel::inbound_session`]):
    /// dispatched as that session's viewer dispatches to the handler, so `@user` is the identity bound to the session (EXEC-FIELD-3).
    pub(crate) fn start_inbound_in_session<'a>(
        &self,
        route: &InboundRoute,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
        credential: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        // A delivery is an outside caller's request to its hook's handler.
        let _posted = self.enter_posted_to([route.trait_name.clone()].into());
        self.start_dispatch(&route.trait_name, None, &route.event, inbound_payload(route, headers, raw_body, credential), None, None)
    }

    /// [`Self::start_inbound`] for a delivery that names the session it works for: the program's message, as
    /// every inbound delivery is, working for that session's viewer, so `@user` is the identity bound to the session
    /// (EXEC-FIELD-3) in the handler and in every boot trait it reaches (EXEC-DIST-9). This turn is the program's.
    pub(crate) fn start_inbound_as_session<'a>(
        &self,
        session: &str,
        route: &InboundRoute,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
        raw_body: &str,
        credential: Option<&str>,
    ) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        let _asker = self.enter_asker(Some(Arc::from(session)));
        let _posted = self.enter_posted_to([route.trait_name.clone()].into());
        self.start_dispatch_program(&route.trait_name, &route.event, inbound_payload(route, headers, raw_body, credential))
    }
}

/// An inbound answer as `program/dispatch` reports it: `{ status, body, headers? }`.
pub fn inbound_answer_value(answer: InboundAnswer) -> Value {
    let mut out = ValueMap::default();
    out.insert("status".into(), Value::Int(answer.status.into()));
    out.insert("body".into(), Value::string(answer.body));
    if let Some(headers) = answer.headers {
        let headers: ValueMap = headers.into_iter().map(|(name, value)| (name.into(), Value::string(value))).collect();
        out.insert("headers".into(), Value::object(headers));
    }
    Value::object(out)
}

/// An inbound delivery whose dispatch failed: the failure's `(code, status)` and `kind` as every host names them.
#[cfg(feature = "std")]
pub fn inbound_dispatch_failed(error: &DispatchError) -> InboundAnswer {
    let refusal = error.refusal();
    let body = serde_json::json!({ "error": error.to_string(), "code": refusal.code, "kind": error.failure_kind().as_str() });
    InboundAnswer { status: refusal.status, body: body.to_string(), stderr: None, headers: None, exit: None }
}

/// One delivery as it is posted ([`post_inbound`]).
#[cfg(feature = "std")]
pub struct InboundDelivery {
    pub route: InboundRoute,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub credential: Option<String>,
    /// The session the delivery names.
    pub session: Option<String>,
}

/// Who a delivery is posted for and where ([`post_inbound`]).
#[cfg(feature = "std")]
pub struct InboundPost {
    pub client: Option<String>,
    pub locale: Option<String>,
    pub to: super::viewer_dispatch::PostTo,
    /// The opener's operation, entered on whichever turn the delivery leaves as.
    pub op: Option<super::OpId>,
}

#[cfg(feature = "std")]
type InboundRan = Box<dyn FnOnce(&DispatchOutcomes) + Send>;

/// Post `delivery` from `turn` and hand `done` its answer once it is decided; no thread waits. A delivery whose handler
/// runs in the session it names leaves as that session's turn, else as `turn` (EXEC-INBOUND-1).
#[cfg(feature = "std")]
pub fn post_inbound(kernel: Arc<RuntimeKernel>, turn: crate::kernel::Turn<'_>, delivery: InboundDelivery, post: InboundPost, done: Box<dyn FnOnce(InboundAnswer) + Send>) {
    deliver_posted(kernel, turn, delivery, post, None, None, done)
}

/// Deliver `delivery`, which names no tab, for a host that serves one caller at a time and waits on its own thread
/// (EXEC-INBOUND-1): the delivering dispatch's answer, else the first a later dispatch emits while this kernel owes
/// work, up to `timeout`. The kernel keeps its clock while it waits.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub fn deliver_inbound_waiting(kernel: &Arc<RuntimeKernel>, delivery: InboundDelivery, timeout: Option<std::time::Duration>) -> InboundAnswer {
    let InboundDelivery { route, headers, body, credential, session } = delivery;
    let wait = kernel.await_inbound(&route);
    let start = inbound_start(Arc::clone(kernel), route.clone(), headers, body, credential, session);
    let dispatch = super::viewer_dispatch::ViewerDispatch::new(None, Some(wait.lineage()), start);
    let reply = kernel.program_turn().post_dispatch(dispatch, super::viewer_dispatch::PostTo::Viewer);
    let landed = kernel.told_to_host(|told| reply.when_ready(told));
    let outcomes = match landed.map_err(DispatchError::from).and_then(|landed| landed) {
        Ok(outcomes) => outcomes,
        Err(error) => return inbound_dispatch_failed(&error),
    };
    if RuntimeKernel::inbound_answered(&route, &outcomes) {
        return RuntimeKernel::inbound_answer(&route, &outcomes);
    }
    kernel.keep_clock();
    wait.answer_once_nothing_is_owed(&outcomes, kernel, timeout)
}

/// [`post_inbound`]; `sent` names the step that sends it, `ran` sees what the delivering dispatch ran before `done`.
#[cfg(feature = "std")]
fn deliver_posted(
    kernel: Arc<RuntimeKernel>,
    turn: crate::kernel::Turn<'_>,
    delivery: InboundDelivery,
    post: InboundPost,
    sent: Option<(super::process::Sender, super::process::Origin, super::process::ProcessId)>,
    ran: Option<InboundRan>,
    done: Box<dyn FnOnce(InboundAnswer) + Send>,
) {
    let InboundDelivery { route, headers, body, credential, session } = delivery;
    let wait = kernel.await_inbound(&route);
    if let Some((super::process::Sender::Waits, _, asker)) = &sent {
        wait.lineage().awaited_by(asker.clone());
    }
    let visitor = session.is_none().then(|| kernel.enter_scratch_session());
    // A visitor's delivery leaves no trace of the sending step's context, so it inherits no program authority.
    let turn = match &visitor {
        Some(_) => turn.carrying(kernel.program_turn()),
        None => turn,
    };
    let session = match &visitor {
        Some(visitor) => visitor.scratch_id().map(str::to_string),
        None => session,
    };
    let turn = match kernel.inbound_session(&route, session.as_deref()) {
        Some(session) => turn.carrying(kernel.host_turn(Some(session))),
        None => turn,
    };
    let start = inbound_start(Arc::clone(&kernel), route.clone(), headers, body, credential, session);
    let dispatch = super::viewer_dispatch::ViewerDispatch::new(post.client, Some(wait.lineage()), start).in_locale(post.locale.as_deref());
    // Registered after the dispatch holds its ticket, so it cannot fire before the run.
    if let Some(visitor) = visitor {
        end_when_settled(&wait.lineage(), visitor);
    }
    let dispatch = match &sent {
        Some((sender, origin, _)) => dispatch.sent_by(*sender, origin),
        None => dispatch,
    };
    let reply = {
        let _op = post.op.map(|op| turn.enter_op(op));
        turn.post_dispatch(dispatch, post.to)
    };
    drop(turn);
    reply.when_ready(move |landed| match landed {
        Err(error) => done(inbound_dispatch_failed(&error)),
        Ok(outcomes) => {
            if let Some(ran) = ran {
                ran(&outcomes);
            }
            if RuntimeKernel::inbound_answered(&route, &outcomes) {
                done(RuntimeKernel::inbound_answer(&route, &outcomes))
            } else {
                wait.answer_then(outcomes, || false, done)
            }
        }
    });
}

/// Hold a visitor's session until nothing its delivery started is still open.
#[cfg(feature = "std")]
fn end_when_settled(lineage: &Arc<super::mount_barrier::MountLineage>, visitor: super::viewer_scope::SessionEntry) {
    lineage.when_settled(Box::new(move || drop(visitor)));
}

/// The live items of a delivery a program's own step sent, published through the host port.
#[cfg(feature = "std")]
fn publish_delivered(kernel: &RuntimeKernel, asker: &crate::resumable::Asker, trait_name: &str, event: &str, outcomes: &DispatchOutcomes) {
    let mut response = crate::effects::response::EventResponse::from_process_results(outcomes, trait_name, event);
    kernel.stamp_emitted_sources(&mut response);
    let turn = kernel.asked_turn(asker);
    let session = turn.thread_session();
    turn.seal_pushed(trait_name, &mut response, outcomes, session.as_deref());
    // A program-wide step serving someone keeps who asked, not a session of its own.
    let answered = session.as_deref().or(asker.client()).or(asker.session());
    let items = kernel.live_items_stepped_in(&response, None, answered);
    drop(turn);
    let runner = kernel.owner_runner.read().clone();
    if let Some(runner) = runner.and_then(|runner| runner.upgrade()) {
        runner.publish_live(items);
    }
}

impl crate::kernel::Turn<'_> {
    /// `program/dispatch { inbound }`: the kernel delivers it as its own work and no host is asked (EXEC-INBOUND-1).
    /// Unkeyed the asking step parks until the answer is decided; keyed it comes as the call site's event.
    #[cfg(feature = "std")]
    pub(super) fn dispatch_inbound(&self, name: String, headers: ValueMap, body: String, session: Option<String>) -> Result<Value, orbital_core_base::agent_ports::AgentPortFailure> {
        use orbital_core_base::agent_ports::AgentPortFailure;
        let route = match self.kernel().inbound_route(&name) {
            Ok(route) => route,
            Err(refused) => return Ok(inbound_answer_value(refused)),
        };
        let looked = match &route.verifies {
            Some(verifies) => self.step_io().secret(&verifies.credential, None).map(|value| value.map(|secret| secret.into_inner())),
            None => Ok(None),
        };
        let credential = match RuntimeKernel::inbound_credential(&route, &LookedUp(looked)) {
            Ok(credential) => credential,
            Err(failed) => return Ok(inbound_answer_value(failed)),
        };
        let texts = headers
            .iter()
            .map(|(header, value)| match value {
                Value::String(value) => Ok((header.to_string(), value.to_string())),
                _ => Err(AgentPortFailure::plain(format!("program/dispatch: the inbound header {header} is not a string"))),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let call = vec![Value::object(orbital_core_base::agent_ports::inbound_ask_of(name, body.clone(), headers, session.clone()))];
        let kernel = self.shared_kernel()?;
        let context = self.thread_context();
        let tab = context.host().and_then(|host| host.client());
        let asker = crate::resumable::Asker::new(self.asking_session()).in_context(context).serving(tab.as_deref(), self.thread_lineage());
        let sender = if self.step_io().keyed_call() { super::process::Sender::DoesNotWait } else { super::process::Sender::Waits };
        let origin = self.origin();
        let asking = self.running_process();
        let delivery = InboundDelivery { route, headers: texts, body, credential, session };
        let work = crate::resumable::GuestWorkOnce::asked(Box::new(move |answering, done| {
            let done = super::guests::owed(done);
            let turn = kernel.asked_turn(&asker).answering(answering);
            let post = InboundPost {
                client: asker.client().or(asker.session()).map(str::to_string),
                locale: asker.locale().map(str::to_string),
                to: super::viewer_dispatch::PostTo::Viewer,
                op: None,
            };
            let (publishing, asked_by) = (Arc::clone(&kernel), asker.clone());
            let (trait_name, event) = (delivery.route.trait_name.clone(), delivery.route.event.clone());
            let ran: InboundRan = Box::new(move |outcomes| publish_delivered(&publishing, &asked_by, &trait_name, &event, outcomes));
            deliver_posted(Arc::clone(&kernel), turn, delivery, post, Some((sender, origin, asking)), Some(ran), Box::new(move |answer| done(Ok(inbound_answer_value(answer)))));
        }));
        self.step_io()
            .guest_work("program/dispatch", work, call)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
    }

    #[cfg(not(feature = "std"))]
    pub(super) fn dispatch_inbound(&self, _: String, _: ValueMap, _: String, _: Option<String>) -> Result<Value, orbital_core_base::agent_ports::AgentPortFailure> {
        Err(orbital_core_base::agent_ports::AgentPortFailure::plain("program/dispatch: this build delivers no inbound request"))
    }
}

/// The one credential a route verifies, already looked up through the step's `Secret` ask.
#[cfg(feature = "std")]
struct LookedUp(Result<Option<String>, String>);

#[cfg(feature = "std")]
impl crate::secret_source::SecretSource for LookedUp {
    fn secret(&self, _: &str) -> Result<Option<String>, String> {
        self.0.clone()
    }
}

#[cfg(feature = "std")]
impl InboundWait {
    /// The lineage the delivery is begun in.
    pub fn lineage(&self) -> Arc<super::mount_barrier::MountLineage> {
        Arc::clone(&self.lineage)
    }

    /// The answer of a delivery its delivering dispatch left unanswered ([`RuntimeKernel::inbound_answered`] false): the
    /// first answer any later dispatch emits. When the delivery's lineage holds no open ticket and no answer has come,
    /// nothing it caused can answer any more, and `ticks_wanted` is the one reason left to keep waiting (a `[background]`
    /// tick may answer; whoever runs ticks calls `lineage().notify()` after each pass): the answer is
    /// `inbound-unanswered`, naming the handler and what the other dispatches failed with. When `timeout` elapses first it
    /// is the `inbound-timeout` answer.
    pub fn answer(&self, outcomes: &DispatchOutcomes, ticks_wanted: impl Fn() -> bool + Send + Sync + 'static, timeout: Option<std::time::Duration>) -> InboundAnswer {
        let (slot, route) = (&self.waiter.slot, &self.waiter.route);
        self.settle_without_reply(Arc::new(ticks_wanted));
        let pool = self.pool.upgrade();
        let watched: Arc<dyn super::call::Poke + Send + Sync> = Arc::clone(&self.lineage) as Arc<dyn super::call::Poke + Send + Sync>;
        self.wake.watch(&watched);
        // A ring before the watch began is not lost: the settle check runs once more now.
        self.lineage.notify();
        if let Err(diverged) = super::scheduler::host_wait::wait_for_answer(pool.as_ref(), slot, timeout) {
            return inbound_down_answer(&super::call::Down::Crashed(diverged.to_string()), route, &self.waiter.failures.lock());
        }
        match slot.reply() {
            Some(Ok(answer)) => answer,
            Some(Err(down)) => inbound_down_answer(&down, route, &self.waiter.failures.lock()),
            None => RuntimeKernel::inbound_answer(route, outcomes),
        }
    }

    /// [`Self::answer`] for a host that serves one caller: whatever `kernel` still owes is work this delivery caused, so
    /// a retry a timer starts answers as the first try would (EXEC-CONC-10, EXEC-INBOUND-1).
    pub fn answer_once_nothing_is_owed(&self, outcomes: &DispatchOutcomes, kernel: &Arc<RuntimeKernel>, timeout: Option<std::time::Duration>) -> InboundAnswer {
        let kernel = Arc::clone(kernel);
        self.answer(outcomes, move || kernel.work_owed(), timeout)
    }

    /// [`Self::answer`] with no deadline, handed to `done` once it is decided; no thread waits.
    pub fn answer_then(self, outcomes: DispatchOutcomes, ticks_wanted: impl Fn() -> bool + Send + Sync + 'static, done: Box<dyn FnOnce(InboundAnswer) + Send>) {
        let InboundWait { waiter, lineage, pool: _, wake, _enrolled: enrolled } = self;
        settle_check(Arc::clone(&lineage), Arc::clone(&waiter.slot), Arc::new(ticks_wanted));
        let watched: Arc<dyn super::call::Poke + Send + Sync> = Arc::clone(&lineage) as Arc<dyn super::call::Poke + Send + Sync>;
        wake.watch(&watched);
        lineage.notify();
        let slot = Arc::clone(&waiter.slot);
        slot.when_ready(Box::new(move || {
            let (_watched, _enrolled) = (watched, enrolled);
            let route = &waiter.route;
            done(match waiter.slot.reply() {
                Some(Ok(answer)) => answer,
                Some(Err(down)) => inbound_down_answer(&down, route, &waiter.failures.lock()),
                None => RuntimeKernel::inbound_answer(route, &outcomes),
            });
        }));
    }

    /// Register the decision that nothing can answer any more: each time the lineage changes, the wake that runs it fills
    /// the reply slot with [`Down::NoReply`] when no ticket is open and `ticks_wanted` is false. No thread waits for it.
    pub fn settle_without_reply(&self, ticks_wanted: Arc<dyn Fn() -> bool + Send + Sync>) {
        settle_check(Arc::clone(&self.lineage), Arc::clone(&self.waiter.slot), ticks_wanted);
    }
}

#[cfg(feature = "std")]
fn settle_check(lineage: Arc<super::mount_barrier::MountLineage>, slot: Arc<super::call::CallSlot<InboundAnswer>>, ticks_wanted: Arc<dyn Fn() -> bool + Send + Sync>) {
    use super::call::Down;
    let lost = |lineage: &super::mount_barrier::MountLineage| {
        if lineage.open_tickets() == 0 && !ticks_wanted() {
            Some(Down::NoReply)
        } else if lineage.waits_on_its_asker() {
            Some(Down::Refused("the process that delivered it waits for this answer, and all the work that could bring it waits for that process (EXEC-CONC-14)".to_string()))
        } else {
            None
        }
    };
    if slot.ready() {
        return;
    }
    if let Some(down) = lost(&lineage) {
        slot.fill(Err(down));
        return;
    }
    let (next_lineage, next_slot, next_ticks) = (Arc::clone(&lineage), Arc::clone(&slot), Arc::clone(&ticks_wanted));
    lineage.when_changed(Box::new(move || settle_check(next_lineage, next_slot, next_ticks)));
    if let Some(down) = lost(&lineage) {
        slot.fill(Err(down));
    }
}

/// The one rendering of the end of an inbound wait that brought no answer.
#[cfg(feature = "std")]
pub(crate) fn inbound_down_answer(down: &super::call::Down, route: &InboundRoute, failures: &[String]) -> InboundAnswer {
    use super::call::Down;
    let end = match down {
        Down::NoReply => InboundEnd::Unanswered,
        Down::Timeout => InboundEnd::Timeout,
        Down::Crashed(why) => InboundEnd::Crashed(why),
        Down::Cancelled => InboundEnd::Cancelled,
        Down::Ended(why) => InboundEnd::Ended(why),
        Down::Refused(why) => InboundEnd::Refused(why),
        Down::ReRegistered(why) => InboundEnd::ReRegistered(why),
    };
    inbound_end_answer(end, &route.trait_name, &route.event, failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use crate::entity_source::InMemoryEntityCache;
    use crate::CascadeCut;
    use serde_json::json;

    fn kernel(inbound: serde_json::Value) -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "CalendarApp",
            "inbound": inbound,
            "typeContractVersion": 1, "orbitals": [{
                "name": "Cal",
                "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Push",
                    "linkedEntity": "Req",
                    "emits": [{ "event": "PUSH_ANSWERED" }, { "event": "CAL_REMOTE_CHANGED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "PUSH", "inbound": { "name": "google-calendar", "answers": "PUSH_ANSWERED",
                            "verifies": { "header": "x-goog-channel-token", "credential": "CHANNEL_TOKEN" } } }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "PUSH",
                              "guard": ["=", "@payload.verified", false],
                              "effects": [["emit", "PUSH_ANSWERED", { "status": 400, "body": "{\"error\":\"bad-token\"}" }]] },
                            { "from": "idle", "to": "idle", "event": "PUSH",
                              "guard": ["=", "@payload.headers.x-goog-resource-state", "sync"],
                              "effects": [["emit", "PUSH_ANSWERED", { "status": 200, "body": "{\"ok\":true,\"dispatched\":false}" }]] },
                            { "from": "idle", "to": "idle", "event": "PUSH",
                              "guard": ["=", "@payload.headers.x-goog-resource-state", "exists"],
                              "effects": [
                                ["emit", "CAL_REMOTE_CHANGED", { "resourceState": "@payload.headers.x-goog-resource-state" }],
                                ["emit", "PUSH_ANSWERED", { "status": 200, "body": "{\"ok\":true,\"dispatched\":true}" }]
                              ] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn ledger_kernel() -> (Arc<InMemoryEntityCache>, Arc<RuntimeKernel>) {
        let cache = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "LedgerApp", "inbound": ["billing"], "typeContractVersion": 1, "orbitals": [{
                "name": "Bills",
                "entity": { "name": "Plan", "persistence": "persistent", "collection": "plans",
                    "access_waivers": { "create_server": "written from the billing provider's hook" },
                    "fields": [{ "name": "id", "type": "string" }, { "name": "tier", "type": "string" }] },
                "traits": [{
                    "name": "Hook", "linkedEntity": "Plan",
                    "emits": [{ "event": "HOOK_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "CALLED", "inbound": { "name": "billing", "answers": "HOOK_ANSWERED" } }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "CALLED", "effects": [
                            ["persist", "create", "Plan", { "id": "p1", "tier": "solo" }],
                            ["emit", "HOOK_ANSWERED", { "status": 200, "body": "{}" }]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        (cache, kernel)
    }

    struct NoSecrets;

    impl crate::secret_source::SecretSource for NoSecrets {
        fn secret(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
    }

    // EXEC-FIELD-3: a delivery naming no session is the signed-out visitor's step, never the program's.
    #[test]
    fn q1_an_unnamed_inbound_delivery_writes_nothing_a_signed_out_visitor_may_not() {
        let (cache, kernel) = ledger_kernel();
        let _ = kernel.deliver_inbound("billing", [], "{}", &NoSecrets);
        assert!(cache.find("Plan", "p1").unwrap().is_none());
    }

    fn open_plan_kernel(writer_is_program: bool) -> (Arc<InMemoryEntityCache>, Arc<RuntimeKernel>) {
        let cache = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let access = if writer_is_program {
            json!({ "access_waivers": { "create_server": "written by the program trait" } })
        } else {
            json!({ "create_policy": true })
        };
        let mut entity = json!({ "name": "Plan", "persistence": "persistent", "collection": "plans",
            "fields": [{ "name": "id", "type": "string" }] });
        entity.as_object_mut().unwrap().extend(access.as_object().unwrap().clone());
        let create = json!(["persist", "create", "Plan", { "id": "p1" }]);
        let answered = json!(["emit", "HOOK_ANSWERED", { "status": 200, "body": "{}" }]);
        let hook_effects = if writer_is_program { json!([["emit", "WRITE", {}], answered]) } else { json!([create, answered]) };
        let mut traits = vec![json!({
            "name": "Hook", "linkedEntity": "Plan",
            "emits": [{ "event": "HOOK_ANSWERED" }, { "event": "WRITE" }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "CALLED", "inbound": { "name": "billing", "answers": "HOOK_ANSWERED" } }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "CALLED", "effects": hook_effects }]
            }
        })];
        if writer_is_program {
            traits.push(json!({
                "name": "Writer", "linkedEntity": "Plan",
                "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
                "listens": [{ "event": "WRITE", "triggers": "STORE", "source": { "kind": "trait", "trait": "Hook" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "STORE" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "STORE", "effects": [create] }]
                }
            }));
        }
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "OpenApp", "inbound": ["billing"], "typeContractVersion": 1,
            "orbitals": [{ "name": "Bills", "entity": entity, "traits": traits }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        (cache, kernel)
    }

    // A hook's caller is outside the program, whatever its handler's `stepOwner` says.
    #[test]
    fn a_program_owned_hook_handler_has_no_authority_for_an_unnamed_delivery() {
        let cache = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "OwnedApp", "inbound": ["billing"], "typeContractVersion": 1, "orbitals": [{
                "name": "Bills",
                "entity": { "name": "Plan", "persistence": "persistent", "collection": "plans",
                    "access_waivers": { "create_server": "written by the program trait" }, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Hook", "linkedEntity": "Plan",
                    "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
                    "emits": [{ "event": "HOOK_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "CALLED", "inbound": { "name": "billing", "answers": "HOOK_ANSWERED" } }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "CALLED", "effects": [
                            ["persist", "create", "Plan", { "id": "p1" }], ["emit", "HOOK_ANSWERED", { "status": 200, "body": "{}" }]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        let _ = kernel.deliver_inbound("billing", [], "{}", &NoSecrets);
        assert!(cache.find("Plan", "p1").unwrap().is_none());
    }

    #[test]
    fn control_q1_a_hook_writes_an_anyone_entity() {
        let (cache, kernel) = open_plan_kernel(false);
        let answer = kernel.deliver_inbound("billing", [], "{}", &NoSecrets);
        assert_eq!(answer.status, 200, "{answer:?}");
        assert!(cache.find("Plan", "p1").unwrap().is_some());
    }

    #[test]
    fn control_q1_a_hooks_send_to_a_program_trait_writes() {
        let (cache, kernel) = open_plan_kernel(true);
        let answer = kernel.deliver_inbound("billing", [], "{}", &NoSecrets);
        assert_eq!(answer.status, 200, "{answer:?}");
        assert!(cache.find("Plan", "p1").unwrap().is_some());
    }

    #[test]
    fn control_a_sessions_dispatch_of_the_hooks_event_cannot() {
        let (cache, kernel) = ledger_kernel();
        let turn = kernel.host_turn(Some("s1"));
        let payload: Value = from_json_value(&json!({ "headers": {}, "rawBody": "{}" })).unwrap();
        let _ = turn.dispatch("Hook", None, "CALLED", payload);
        assert!(cache.find("Plan", "p1").unwrap().is_none());
    }

    struct Vault(Option<&'static str>);

    impl crate::secret_source::SecretSource for Vault {
        fn secret(&self, name: &str) -> Result<Option<String>, String> {
            assert_eq!(name, "CHANNEL_TOKEN");
            Ok(self.0.map(str::to_string))
        }
    }

    struct Failing;

    impl crate::secret_source::SecretSource for Failing {
        fn secret(&self, _: &str) -> Result<Option<String>, String> {
            Err("vault unreachable".to_string())
        }
    }

    fn deliver_with(
        kernel: &RuntimeKernel,
        name: &str,
        state: &str,
        token: &str,
        secrets: &dyn crate::secret_source::SecretSource,
    ) -> InboundAnswer {
        kernel.deliver_inbound(
            name,
            [
                ("X-Goog-Resource-State", state),
                ("X-Goog-Channel-Token", token),
            ],
            "",
            secrets,
        )
    }

    fn deliver(kernel: &RuntimeKernel, name: &str, state: &str, token: &str) -> InboundAnswer {
        deliver_with(kernel, name, state, token, &Vault(Some("t")))
    }

    fn late_kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "LateApp", "inbound": ["late"], "typeContractVersion": 1, "orbitals": [{
                "name": "Late",
                "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Hook", "linkedEntity": "Req",
                    "emits": [{ "event": "HOOK_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HOOK", "inbound": { "name": "late", "answers": "HOOK_ANSWERED" } }, { "key": "LATER" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "HOOK", "effects": [] },
                            { "from": "idle", "to": "idle", "event": "LATER", "effects": [["emit", "HOOK_ANSWERED", { "status": 200, "body": "{\"late\":true}" }]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// `trait_name`'s `event` dispatched as work of `wait`'s delivery chain.
    fn in_chain(kernel: &RuntimeKernel, wait: &InboundWait, trait_name: &str, event: &str, payload: Value) -> DispatchOutcomes {
        let turn = kernel.program_turn();
        let _chain = turn.in_lineage(Some(wait.lineage()));
        turn.dispatch_program(trait_name, event, payload).unwrap()
    }

    fn delivered_unanswered(kernel: &RuntimeKernel) -> (InboundRoute, DispatchOutcomes) {
        let route = kernel.inbound_route("late").unwrap();
        let payload = inbound_payload(&route, [], "", None);
        let outcomes = kernel.program_turn().dispatch_program(&route.trait_name, &route.event, payload).unwrap();
        assert!(!RuntimeKernel::inbound_answered(&route, &outcomes));
        (route, outcomes)
    }

    // G-ORBITAL-CORE-330: the answer is the handler's emit in a dispatch of the delivery's own chain.
    #[test]
    fn a_later_dispatch_of_the_deliverys_own_chain_answers_the_kernel_side_wait() {
        let kernel = late_kernel();
        let route = kernel.inbound_route("late").unwrap();
        let wait = kernel.await_inbound(&route);
        let outcomes = in_chain(&kernel, &wait, &route.trait_name, &route.event, inbound_payload(&route, [], "", None));
        in_chain(&kernel, &wait, &route.trait_name, "LATER", Value::Null);
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(5)));
        assert_eq!((answer.status, answer.body.as_str()), (200, r#"{"late":true}"#));
    }

    #[test]
    fn edge_an_unrelated_dispatchs_emit_of_the_answer_event_does_not_answer_the_wait() {
        let kernel = late_kernel();
        let route = kernel.inbound_route("late").unwrap();
        let wait = kernel.await_inbound(&route);
        let outcomes = in_chain(&kernel, &wait, &route.trait_name, &route.event, inbound_payload(&route, [], "", None));
        kernel.program_turn().dispatch_program(&route.trait_name, "LATER", Value::Null).unwrap();
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(5)));
        assert_eq!(answer.status, 500, "{answer:?}");
        assert!(answer.body.contains("inbound-unanswered"), "{}", answer.body);
    }

    fn retry_kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "RetryApp", "inbound": ["late"], "typeContractVersion": 1, "orbitals": [{
                "name": "Late",
                "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Hook", "linkedEntity": "Req",
                    "emits": [{ "event": "HOOK_ANSWERED" }],
                    "ticks": [{ "name": "retry", "interval": 1000, "runsInBackground": true, "appliesTo": ["waiting"], "effects": [["emit", "HOOK_ANSWERED", { "status": 200, "body": "{\"retried\":true}" }]] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }],
                        "events": [{ "key": "HOOK", "inbound": { "name": "late", "answers": "HOOK_ANSWERED" } }],
                        "transitions": [{ "from": "idle", "to": "waiting", "event": "HOOK", "effects": [] }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    // G-CROSS-960: a `[background]` tick answers a delivery only when the delivery's own chain moved its trait into a
    // state the tick waits on.
    #[test]
    fn a_background_tick_the_deliverys_chain_armed_answers_the_wait() {
        let kernel = retry_kernel();
        let route = kernel.inbound_route("late").unwrap();
        let wait = kernel.await_inbound(&route);
        let outcomes = in_chain(&kernel, &wait, &route.trait_name, &route.event, inbound_payload(&route, [], "", None));
        assert!(!RuntimeKernel::inbound_answered(&route, &outcomes));
        assert_eq!(kernel.send_due_tick("Hook", "retry"), super::super::owners::DueTickSent::Sent);
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(5)));
        assert_eq!((answer.status, answer.body.as_str()), (200, r#"{"retried":true}"#));
    }

    #[test]
    fn control_a_background_tick_armed_outside_the_deliverys_chain_does_not_answer_it() {
        let kernel = retry_kernel();
        let route = kernel.inbound_route("late").unwrap();
        let wait = kernel.await_inbound(&route);
        let payload = inbound_payload(&route, [], "", None);
        let outcomes = kernel.program_turn().dispatch_program(&route.trait_name, &route.event, payload).unwrap();
        assert_eq!(kernel.send_due_tick("Hook", "retry"), super::super::owners::DueTickSent::Sent);
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(5)));
        assert_eq!(answer.status, 500, "{answer:?}");
        assert!(answer.body.contains("inbound-unanswered"), "{}", answer.body);
    }

    #[test]
    fn control_with_no_later_dispatch_and_no_open_ticket_the_wait_is_unanswered() {
        let kernel = late_kernel();
        let route = kernel.inbound_route("late").unwrap();
        let wait = kernel.await_inbound(&route);
        let payload = inbound_payload(&route, [], "", None);
        let outcomes = kernel.program_turn().dispatch_program(&route.trait_name, &route.event, payload).unwrap();
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(5)));
        assert_eq!(answer.status, 500);
        assert!(answer.body.contains("inbound-unanswered"), "{}", answer.body);
    }

    #[test]
    fn edge_an_open_ticket_keeps_the_wait_until_its_work_answers() {
        let kernel = Arc::new(late_kernel());
        let (route, outcomes) = delivered_unanswered(&kernel);
        let wait = Arc::new(kernel.await_inbound(&route));
        let ticket = wait.lineage().ticket();
        let later = Arc::clone(&kernel);
        let chain = Arc::clone(&wait);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            in_chain(&later, &chain, "Hook", "LATER", Value::Null);
            drop(ticket);
        });
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(5)));
        worker.join().unwrap();
        assert_eq!(answer.status, 200, "{answer:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_inbound_wait_times_out_while_later_work_is_outstanding() {
        let kernel = late_kernel();
        kernel.serve_here();
        let (route, outcomes) = delivered_unanswered(&kernel);
        let wait = kernel.await_inbound(&route);
        let _ticket = wait.lineage().ticket();
        let queue = kernel.here_runner.get().and_then(|runner| runner.shared_queue()).expect("a calling-thread kernel");
        let _landing = crate::kernel::scheduler::driven::Landing::on(queue, |queue| Some(&**queue)).expect("counted");
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || told.send(wait.answer(&outcomes, || false, Some(std::time::Duration::from_millis(100)))));
        let answer = heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the timeout was not honoured");
        assert!(answer.body.contains("inbound-timeout"), "{}", answer.body);
    }

    #[test]
    fn the_handlers_own_emit_is_the_answer() {
        let k = kernel(json!(["google-calendar"]));
        let ack = deliver(&k, "google-calendar", "sync", "t");
        assert_eq!(
            (ack.status, ack.body.as_str()),
            (200, r#"{"ok":true,"dispatched":false}"#)
        );
        let dispatched = deliver(&k, "google-calendar", "exists", "t");
        assert_eq!(
            (dispatched.status, dispatched.body.as_str()),
            (200, r#"{"ok":true,"dispatched":true}"#)
        );
        let refused = deliver(&k, "google-calendar", "exists", "wrong");
        assert_eq!(
            (refused.status, refused.body.as_str()),
            (400, r#"{"error":"bad-token"}"#)
        );
    }

    fn register_second_program(kernel: &RuntimeKernel, hook: &str) {
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "SecondApp", "inbound": [hook], "typeContractVersion": 1, "orbitals": [{
                "name": "Second",
                "entity": { "name": "Ping", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "SecondHook", "linkedEntity": "Ping",
                    "emits": [{ "event": "SECOND_ANSWERED" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "CALLED", "inbound": { "name": hook, "answers": "SECOND_ANSWERED" } }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "CALLED",
                            "effects": [["emit", "SECOND_ANSWERED", { "status": 200, "body": "{\"second\":true}" }]] }]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
    }

    #[test]
    fn c79_two_programs_serving_one_hook_name_refuse() {
        let k = kernel(json!(["google-calendar"]));
        register_second_program(&k, "google-calendar");
        let answer = deliver(&k, "google-calendar", "sync", "t");
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (404, r#"{"error":"Unknown hook provider: google-calendar"}"#)
        );
    }

    #[test]
    fn control_c79_one_handler_answers() {
        let k = kernel(json!(["google-calendar"]));
        register_second_program(&k, "slack");
        let calendar = deliver(&k, "google-calendar", "sync", "t");
        assert_eq!((calendar.status, calendar.body.as_str()), (200, r#"{"ok":true,"dispatched":false}"#));
        let slack = deliver(&k, "slack", "sync", "t");
        assert_eq!((slack.status, slack.body.as_str()), (200, r#"{"second":true}"#));
    }

    #[test]
    fn control_a_name_the_app_does_not_declare_is_404_and_runs_nothing() {
        let k = kernel(json!([]));
        let answer = deliver(&k, "google-calendar", "sync", "t");
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (404, r#"{"error":"Unknown hook provider: google-calendar"}"#)
        );
        assert_eq!(
            deliver(&kernel(json!(["google-calendar"])), "slack", "sync", "t").status,
            404
        );
    }

    #[test]
    fn a_delivery_no_arm_takes_is_unanswered() {
        let k = kernel(json!(["google-calendar"]));
        let answer = deliver(&k, "google-calendar", "not_exists", "t");
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (500, inbound_unanswered_after("Push", "PUSH", &[]).body.as_str())
        );
    }

    #[test]
    fn the_kernel_checks_the_sender_against_the_credential_and_an_unset_credential_is_refused() {
        let k = kernel(json!(["google-calendar"]));
        let ok = deliver_with(
            &k,
            "google-calendar",
            "exists",
            "s3cret",
            &Vault(Some("s3cret")),
        );
        assert_eq!(ok.status, 200);
        let bad = deliver_with(
            &k,
            "google-calendar",
            "exists",
            "guess",
            &Vault(Some("s3cret")),
        );
        assert_eq!(
            (bad.status, bad.body.as_str()),
            (400, r#"{"error":"bad-token"}"#)
        );
        let unset = deliver_with(&k, "google-calendar", "exists", "anything", &Vault(None));
        assert_eq!(unset.status, 401, "a route verifying a credential the host holds no value for runs nothing: {}", unset.body);
    }

    #[test]
    fn control_a_credential_lookup_that_fails_is_a_500_and_runs_nothing() {
        let k = kernel(json!(["google-calendar"]));
        let answer = deliver_with(&k, "google-calendar", "sync", "t", &Failing);
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (500, r#"{"error":"vault unreachable"}"#)
        );
    }

    #[test]
    fn an_inbound_event_is_named_only_by_the_hook_intake() {
        let k = kernel(json!(["google-calendar"]));
        assert_eq!(
            k.inbound_only_trait("Cal", Some("Push"), "PUSH"),
            Some("Push".to_string())
        );
        assert_eq!(
            k.inbound_only_trait("Cal", None, "PUSH"),
            Some("Push".to_string())
        );
        assert_eq!(k.inbound_only_trait("Cal", Some("Push"), "INIT"), None);
        assert_eq!(k.inbound_only_trait("Other", None, "PUSH"), None);
    }

    #[test]
    fn a_later_dispatch_of_the_handler_carries_a_late_answer_and_no_other_does() {
        let kernel = kernel(json!(["google-calendar"]));
        let route = kernel.inbound_route("google-calendar").unwrap();
        let answered = kernel
            .program_turn().dispatch(
                &route.trait_name,
                None,
                "PUSH",
                from_json_value(&json!({ "headers": { "x-goog-resource-state": "sync" }, "verified": true }))
                .unwrap(),
            )
            .unwrap();
        let late = RuntimeKernel::inbound_late_answer(&route, &answered)
            .expect("the handler emitted the answer event");
        assert_eq!(late.status, 200);
        assert!(RuntimeKernel::inbound_answered(&route, &answered));
        let silent = kernel
            .program_turn().dispatch(
                &route.trait_name,
                None,
                "PUSH",
                from_json_value(&json!({ "headers": { "x-goog-resource-state": "gone" }, "verified": true }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            RuntimeKernel::inbound_late_answer(&route, &silent),
            None,
            "control: no answer event, no late answer"
        );
        assert!(!RuntimeKernel::inbound_answered(&route, &silent));
        let mut elsewhere = route.clone();
        elsewhere.trait_name = "Other".to_string();
        assert_eq!(
            RuntimeKernel::inbound_late_answer(&elsewhere, &answered),
            None,
            "control: another trait's emit answers nothing"
        );
    }

    fn unanswered_delivery() -> (Arc<RuntimeKernel>, InboundRoute, InboundWait, DispatchOutcomes) {
        let kernel = kernel(json!(["google-calendar"]));
        let route = kernel.inbound_route("google-calendar").unwrap();
        let wait = kernel.await_inbound(&route);
        let payload = from_json_value(&json!({ "headers": { "x-goog-resource-state": "gone" }, "verified": true }))
        .unwrap();
        let outcomes = kernel
            .program_turn().dispatch(&route.trait_name, None, "PUSH", payload)
            .unwrap();
        assert!(!RuntimeKernel::inbound_answered(&route, &outcomes));
        (kernel, route, wait, outcomes)
    }

    // The settle wake decides: with the lineage settled and no ticks wanted the slot holds NoReply before any thread calls `answer`.
    #[test]
    fn the_lineage_settling_fills_no_reply_before_any_thread_answers() {
        let (_kernel, _route, wait, _outcomes) = unanswered_delivery();
        let ticket = wait.lineage().ticket();
        wait.settle_without_reply(Arc::new(|| false));
        assert!(wait.waiter.slot.reply().is_none(), "filled with a ticket open");
        drop(ticket);
        assert!(matches!(wait.waiter.slot.reply(), Some(Err(super::super::call::Down::NoReply))));
    }

    // Control: with a tick wanted the settled lineage leaves the slot empty.
    #[test]
    fn control_a_wanted_tick_keeps_the_slot_empty_when_the_lineage_settles() {
        let (_kernel, _route, wait, _outcomes) = unanswered_delivery();
        let ticket = wait.lineage().ticket();
        wait.settle_without_reply(Arc::new(|| true));
        drop(ticket);
        assert!(wait.waiter.slot.reply().is_none());
    }

    fn later_answering_dispatch(kernel: &RuntimeKernel, lineage: Arc<super::super::mount_barrier::MountLineage>) {
        let payload = from_json_value(&json!({ "headers": { "x-goog-resource-state": "exists" }, "verified": true })).unwrap();
        let turn = kernel.program_turn();
        let _chain = turn.in_lineage(Some(lineage));
        turn.dispatch("Push", None, "PUSH", payload).unwrap();
    }

    const LATE_BODY: &str = r#"{"ok":true,"dispatched":true}"#;
    const WAIT_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    fn answered_later(wait: InboundWait, outcomes: DispatchOutcomes) -> std::sync::mpsc::Receiver<InboundAnswer> {
        let (tx, rx) = std::sync::mpsc::channel();
        wait.answer_then(outcomes, || false, Box::new(move |answer| {
            let _ = tx.send(answer);
        }));
        rx
    }

    #[test]
    fn an_answer_emitted_after_answer_then_returned_reaches_its_caller() {
        let (kernel, _route, wait, outcomes) = unanswered_delivery();
        let lineage = wait.lineage();
        let ticket = lineage.ticket();
        let rx = answered_later(wait, outcomes);
        later_answering_dispatch(&kernel, Arc::clone(&lineage));
        drop(ticket);
        let answer = rx.recv_timeout(WAIT_BOUND).expect("answered");
        assert_eq!((answer.status, answer.body.as_str()), (200, LATE_BODY));
    }

    #[test]
    fn control_an_answer_then_wait_nobody_answers_is_unanswered_once_its_last_ticket_goes() {
        let (_kernel, _route, wait, outcomes) = unanswered_delivery();
        let ticket = wait.lineage().ticket();
        let rx = answered_later(wait, outcomes);
        assert!(rx.try_recv().is_err(), "answered with a ticket open");
        drop(ticket);
        let answer = rx.recv_timeout(WAIT_BOUND).expect("answered");
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!((answer.status, body["code"].as_str()), (500, Some("inbound-unanswered")));
    }

    #[test]
    fn the_waiter_leaves_the_table_once_answer_then_has_answered() {
        let (kernel, _route, wait, outcomes) = unanswered_delivery();
        let lineage = wait.lineage();
        let ticket = lineage.ticket();
        let rx = answered_later(wait, outcomes);
        assert_eq!(kernel.reply_waiters.read().len(), 1, "the wait left the table before it was answered");
        later_answering_dispatch(&kernel, Arc::clone(&lineage));
        drop(ticket);
        rx.recv_timeout(WAIT_BOUND).expect("answered");
        assert_eq!(kernel.reply_waiters.read().len(), 0, "the answered wait stayed in the table");
    }

    /// G-ORB-472: a delivery with no answer and no open call left is answered, instead of parking its host forever.
    #[test]
    fn a_delivery_with_no_open_call_left_answers_unanswered_naming_the_handler() {
        let (_kernel, _route, wait, outcomes) = unanswered_delivery();
        let answer = wait.answer(&outcomes, || false, None);
        assert_eq!(answer.status, 500, "{}", answer.body);
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!(
            (
                body["code"].as_str(),
                body["trait"].as_str(),
                body["event"].as_str()
            ),
            (Some("inbound-unanswered"), Some("Push"), Some("PUSH"))
        );
    }

    #[test]
    fn an_unanswered_delivery_names_the_deferred_dispatches_that_failed_while_it_waited() {
        let (kernel, _route, wait, outcomes) = unanswered_delivery();
        kernel.note_inbound_failure("Input LINT_FILE: Payload validation failed for event 'LINT_INPUT': program (wrong-type)");
        let answer = wait.answer(&outcomes, || false, None);
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!(body["code"].as_str(), Some("inbound-unanswered"));
        assert!(body["error"].as_str().is_some_and(|e| e.contains("LINT_INPUT")), "{body}");
        assert_eq!(body["failures"].as_array().map(Vec::len), Some(1));
        let (_kernel, _route, quiet_wait, quiet_outcomes) = unanswered_delivery();
        let quiet = quiet_wait.answer(&quiet_outcomes, || false, None);
        assert!(!quiet.body.contains("failures"), "control: no failure, no failures field");
    }

    #[test]
    fn an_unanswered_delivery_names_the_failed_effect_of_a_sibling_trait_in_its_cascade() {
        let (kernel, _route, wait, mut outcomes) = unanswered_delivery();
        let mut sibling = outcomes[0].1.clone();
        sibling.failure = Some("set @entity.found: strict or over objects".to_string());
        outcomes.push(("LintRuleX".to_string(), sibling));
        kernel.offer_replies(&outcomes, Some(&wait.lineage()));
        kernel.note_inbound_failure("Deferred LATER: refused");
        let answer = wait.answer(&outcomes, || false, None);
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!(body["code"].as_str(), Some("inbound-unanswered"));
        assert_eq!(
            body["failures"],
            json!(["LintRuleX: set @entity.found: strict or over objects", "Deferred LATER: refused"])
        );
        let (_kernel, _route, clean_wait, clean_outcomes) = unanswered_delivery();
        let quiet = clean_wait.answer(&clean_outcomes, || false, None);
        assert!(!quiet.body.contains("failures"), "control: a clean cascade names nothing");
    }

    #[test]
    fn a_plain_answer_names_the_cascade_failures_and_stays_bare_without_any() {
        let (_kernel, route, _wait, mut outcomes) = unanswered_delivery();
        assert_eq!(RuntimeKernel::inbound_answer(&route, &outcomes), inbound_unanswered_after("Push", "PUSH", &[]));
        let mut sibling = outcomes[0].1.clone();
        sibling.failure = Some("boom".to_string());
        outcomes.push(("LintRuleX".to_string(), sibling));
        let body: serde_json::Value = from_json_str(&RuntimeKernel::inbound_answer(&route, &outcomes).body).unwrap();
        assert_eq!(body["code"].as_str(), Some("inbound-unanswered"));
        assert_eq!(body["failures"], json!(["LintRuleX: boom"]));
    }

    #[test]
    fn a_step_cap_cut_in_a_sibling_trait_is_one_of_the_cascade_failures() {
        let (_kernel, _route, _wait, mut outcomes) = unanswered_delivery();
        assert!(RuntimeKernel::cascade_failures(&outcomes).is_empty(), "control: no cut, no failure");
        outcomes[0].1.cascade_cut = Some(CascadeCut { cap: 2000, trait_name: "OrbLintX".to_string(), event: "LINT_FOUND".to_string() });
        let failures = RuntimeKernel::cascade_failures(&outcomes);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("cascade-cap") && failures[0].contains("2000") && failures[0].contains("LINT_FOUND"), "{failures:?}");
    }

    #[test]
    fn control_a_late_answer_emitted_as_the_last_ticket_closes_is_still_the_answer() {
        let (kernel, _route, wait, outcomes) = unanswered_delivery();
        let ticket = wait.lineage().ticket();
        later_answering_dispatch(&kernel, wait.lineage());
        drop(ticket);
        let answer = wait.answer(&outcomes, || false, Some(WAIT_BOUND));
        assert_eq!((answer.status, answer.body.as_str()), (200, LATE_BODY));
    }

    #[test]
    fn control_an_open_ticket_keeps_the_delivery_waiting_for_its_late_answer() {
        let (kernel, _route, wait, outcomes) = unanswered_delivery();
        let ticket = wait.lineage().ticket();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let answer = wait.answer(&outcomes, || false, Some(WAIT_BOUND));
                tx.send(answer).unwrap();
            });
            assert!(rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "an open ticket holds the delivery");
            later_answering_dispatch(&kernel, wait.lineage());
            drop(ticket);
            let answer = rx.recv_timeout(WAIT_BOUND).expect("answered");
            assert_eq!((answer.status, answer.body.as_str()), (200, LATE_BODY));
        });
    }

    // The host's bell reaches the lineage itself: the ringing thread decides, and the answering thread only takes the slot.
    #[test]
    fn a_bell_ring_decides_no_reply_on_the_ringing_thread() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (kernel, _route, wait, outcomes) = unanswered_delivery();
        let wanted = Arc::new(AtomicBool::new(true));
        let asked: Arc<std::sync::Mutex<Vec<std::thread::ThreadId>>> = Arc::default();
        let (answered, answer) = std::sync::mpsc::channel();
        let (seen, ticks) = (Arc::clone(&asked), Arc::clone(&wanted));
        std::thread::spawn(move || {
            let ticks_wanted = move || {
                seen.lock().unwrap().push(std::thread::current().id());
                ticks.load(Ordering::SeqCst)
            };
            let _ = answered.send(wait.answer(&outcomes, ticks_wanted, Some(WAIT_BOUND)));
        });
        // Two looks as the settle check registers, two once the bell is watched.
        let started = std::time::Instant::now();
        while asked.lock().unwrap().len() < 4 {
            assert!(started.elapsed() < WAIT_BOUND, "the wait never began");
            std::thread::yield_now();
        }
        wanted.store(false, Ordering::SeqCst);
        kernel.host_wake().ring();
        assert_eq!(answer.recv_timeout(WAIT_BOUND).expect("answered").status, 500);
        assert_eq!(asked.lock().unwrap().last(), Some(&std::thread::current().id()));
    }

    // S9a: the host waits on its one reply slot; the lineage settling fills it with `NoReply`.
    #[test]
    fn a_lineage_settling_with_no_answer_and_no_ticks_wanted_fills_the_reply_slot_with_no_reply() {
        use super::super::call::Down;
        let (_kernel, _route, wait, outcomes) = unanswered_delivery();
        let ticket = wait.lineage().ticket();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| wait.answer(&outcomes, || false, Some(WAIT_BOUND)));
            while wait.lineage().watching() == 0 {
                std::thread::yield_now();
            }
            assert!(wait.waiter.slot.reply().is_none(), "the slot was filled with a ticket open");
            drop(ticket);
            let answer = waiting.join().unwrap();
            assert!(matches!(wait.waiter.slot.reply(), Some(Err(Down::NoReply))));
            assert_eq!(answer.status, 500);
        });
    }

    #[test]
    fn control_a_ticket_open_past_the_timeout_answers_the_delivering_dispatch() {
        let (_kernel, _route, wait, outcomes) = unanswered_delivery();
        let _open = wait.lineage().ticket();
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_millis(100)));
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!(answer.status, 500);
        assert_eq!(
            (body["code"].as_str(), body["trait"].as_str(), body["event"].as_str()),
            (Some("inbound-timeout"), Some("Push"), Some("PUSH")),
            "a wait that ran out is a timeout, not the words for nothing could answer"
        );
    }

    #[test]
    fn each_down_of_an_inbound_wait_renders_through_one_function() {
        use super::super::call::Down;
        let (_kernel, route, _wait, _outcomes) = unanswered_delivery();
        let failures = ["Later: refused".to_string()];
        for (down, code) in [
            (Down::NoReply, "inbound-unanswered"),
            (Down::Timeout, "inbound-timeout"),
            (Down::Crashed("boom".to_string()), "inbound-crashed"),
            (Down::Cancelled, "inbound-cancelled"),
            (Down::Ended("gone".to_string()), "inbound-ended"),
            (Down::Refused("full".to_string()), "inbound-refused"),
            (Down::ReRegistered("again".to_string()), "inbound-reregistered"),
        ] {
            let answer = inbound_down_answer(&down, &route, &failures);
            let body: serde_json::Value = from_json_str(&answer.body).unwrap();
            assert_eq!(answer.status, 500);
            assert_eq!((body["code"].as_str(), body["trait"].as_str(), body["event"].as_str()), (Some(code), Some("Push"), Some("PUSH")), "{down}");
            assert_eq!(body["failures"], json!(["Later: refused"]));
        }
    }

    fn looping_kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "LoopApp",
            "inbound": ["cli-loop"],
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Loop",
                    "linkedEntity": "Run",
                    "emits": [{ "event": "STEP_NEXT" }, { "event": "LOOP_ANSWERED" }],
                    "listens": [{ "event": "STEP_NEXT", "triggers": "STEP", "source": { "kind": "trait", "trait": "Loop" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "LOOP", "inbound": { "name": "cli-loop", "answers": "LOOP_ANSWERED" } }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "LOOP",
                              "effects": [["emit", "STEP_NEXT", { "left": "@payload.body.n" }]] },
                            { "from": "idle", "to": "idle", "event": "STEP",
                              "guard": [">", "@payload.left", 0],
                              "effects": [["emit", "STEP_NEXT", { "left": ["-", "@payload.left", 1] }]] },
                            { "from": "idle", "to": "idle", "event": "STEP",
                              "guard": ["<=", "@payload.left", 0],
                              "effects": [["emit", "LOOP_ANSWERED", { "status": 200, "body": "{\"ok\":true}" }]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// G-ORBITAL-CORE-039: a handler whose answer lies past `CROSS_TRAIT_CASCADE_CAP` is answered with the cut, so a
    /// waiting host (`orb <command>`) is released instead of parked forever.
    #[test]
    fn a_handler_cut_by_the_cascade_cap_answers_the_cut() {
        let k = looping_kernel();
        let steps = CROSS_TRAIT_CASCADE_CAP + 500;
        let answer =
            k.deliver_inbound("cli-loop", [], &format!(r#"{{"n":{steps}}}"#), &Vault(None));
        assert_eq!(answer.status, 500, "{}", answer.body);
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!(body["code"], "cascade-cap");
        assert_eq!(body["cap"], CROSS_TRAIT_CASCADE_CAP);
        assert_eq!(body["trait"], "Loop");
        assert_eq!(body["event"], "STEP");
        let route = k.inbound_route("cli-loop").unwrap();
        let payload = from_json_value(&json!({ "body": { "n": steps } })).unwrap();
        let outcomes = k.program_turn().dispatch("Loop", None, "LOOP", payload).unwrap();
        assert!(
            RuntimeKernel::inbound_answered(&route, &outcomes),
            "the cut settles the delivery"
        );
        assert_eq!(
            RuntimeKernel::inbound_late_answer(&route, &outcomes).map(|a| a.status),
            Some(500)
        );
    }

    #[test]
    fn control_a_handler_under_the_cascade_cap_answers_its_own_emit() {
        let k = looping_kernel();
        let answer = k.deliver_inbound("cli-loop", [], r#"{"n":10}"#, &Vault(None));
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (200, r#"{"ok":true}"#)
        );
        let route = k.inbound_route("cli-loop").unwrap();
        let payload = from_json_value(&json!({ "body": { "n": 10 } })).unwrap();
        let outcomes = k.program_turn().dispatch("Loop", None, "LOOP", payload).unwrap();
        assert!(outcomes.iter().all(|(_, r)| r.cascade_cut.is_none()));
        assert_eq!(
            RuntimeKernel::inbound_late_answer(&route, &outcomes).map(|a| a.status),
            Some(200)
        );
    }
}

/// The start of the delivery `route` with `headers` and `raw_body`, for a host to post through the scheduler's door and
/// never run itself (G-ORBITAL-CORE-379): naming `as_session`, it runs in that session's process when its handler runs per
/// session, else as the program's message working for that session's viewer ([`RuntimeKernel::inbound_session`]).
pub fn inbound_start(
    kernel: Arc<RuntimeKernel>,
    route: InboundRoute,
    headers: Vec<(String, String)>,
    raw_body: String,
    credential: Option<String>,
    as_session: Option<String>,
) -> super::viewer_dispatch::DispatchStart {
    let name = super::viewer_dispatch::DispatchName::Event { trait_name: route.trait_name.clone(), event: route.event.clone() };
    super::viewer_dispatch::DispatchStart::new(name, move |turn| {
        let headers = headers.iter().map(|(name, value)| (name.as_str(), value.as_str()));
        match as_session.as_deref() {
            Some(session) if kernel.inbound_session(&route, Some(session)).is_some() => {
                turn.start_inbound_in_session(&route, headers, &raw_body, credential.as_deref())
            }
            Some(session) => turn.start_inbound_as_session(session, &route, headers, &raw_body, credential.as_deref()),
            None => turn.start_inbound(&route, headers, &raw_body, credential.as_deref()),
        }
    })
}
