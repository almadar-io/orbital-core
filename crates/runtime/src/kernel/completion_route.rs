//! A deferred ask's outcome entering the kernel (EXEC-QUEUE-10): the one path a live host's completion sink and a replayed
//! step's scripted answer both take, so a replay mints, budgets and routes exactly as a live host's completion does.

use super::*;
use crate::resumable::{
    completion_event, program_call_key, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoReply,
    IoRequest, Progress,
};
use super::viewer_dispatch::{HostWait, PostTo, ViewerDispatch};
use orbital_core_base::failure::FailureKind;
use orbital_core_base::os::OsError;

/// A route event a completion dispatched: the event and payload that ran (the failure route when the success payload was
/// refused), whether that is the failure route, and the outcomes of its dispatch.
pub struct DeliveredCompletion {
    pub event: String,
    pub payload: Value,
    pub failed: bool,
    pub result: Result<DispatchOutcomes, DispatchError>,
}

impl RuntimeKernel {
    /// The route event of a deferred os ask's outcome under host key `key`: a deferred `gpu/device-open` mints its device
    /// first. `None` when the route the outcome takes is not declared; the bool is true for the failure route.
    pub fn completion_route(
        &self,
        site: &CallSite,
        key: &str,
        outcome: Result<Value, OsError>,
    ) -> Option<(String, Value, bool)> {
        let outcome = self.gpu_complete(key, outcome);
        let failed = outcome.is_err();
        completion_event(site, key, outcome).map(|(event, payload)| (event, payload, failed))
    }

    /// The refusal of a late answer to an ask a dropped parked dispatch ended: it steps nothing.
    pub(crate) fn refused_route(&self, site: &CallSite, key: &str, event: &str) -> Option<DispatchError> {
        let terminal = site.emit.on_message.as_deref() != Some(event);
        if !self.refuses_closed_ask(key, terminal) {
            return None;
        }
        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, key, "completion:dispatch-dropped");
        let refusal = format!("the dispatch that asked `{}` was dropped while parked: its answer is refused", program_call_key(key));
        Some(DispatchError::Kernel(KernelError::Internal(refusal)))
    }

    /// Whether host key `key` names a deferred ask whose call a dropped parked dispatch closed: its late answer is refused
    /// at the slot and steps nothing, as an ended session's is. A terminal answer lets the call go; a stream's message
    /// keeps it.
    pub(crate) fn refuses_closed_ask(&self, key: &str, terminal: bool) -> bool {
        let calls = &self.session_lives.ask_calls;
        if calls.closed_count() == 0 {
            return false;
        }
        if terminal { calls.release(key) } else { calls.is_closed(key) }
    }

    /// The host settled `key`: no answer to its closed ask can arrive, so its refusal goes.
    pub fn release_closed_ask(&self, key: &str) {
        self.session_lives.ask_calls.release(key);
    }

    /// The host keys of the asks whose dispatch was dropped since the last call, whose host work the host cancels.
    pub fn take_dropped_ask_keys(&self) -> Vec<String> {
        self.session_lives.ask_calls.take_to_cancel()
    }

    /// The asks a dropped parked dispatch ended whose late answers are refused.
    pub(crate) fn dropped_ask_count(&self) -> usize {
        self.session_lives.ask_calls.closed_count()
    }

    fn to_failure_route(route: &mut RouteRun, key: &str, failure: String, error: String, kind: FailureKind) {
        let mut fields = ValueMap::default();
        fields.insert("error".into(), Value::string(error));
        fields.insert("kind".into(), Value::string(kind.as_str().to_string()));
        fields.insert("key".into(), Value::string(program_call_key(key).to_string()));
        (route.event, route.payload, route.failed) = (failure, Value::object(fields), true);
    }
}

impl crate::kernel::Turn<'_> {
    /// Dispatch a completion's route event on its row, `answer` answering the asks it makes, each run driven whole. A
    /// success payload that breaks its route's declared contract is refused at entry (G-CROSS-335) and the ask still
    /// ends: the failure route fires as `{ error, kind: invalid, key }`, never nothing. A refusal raised by an emit further
    /// down the cascade is that cascade's error, not the completion's: the route event stands.
    pub fn dispatch_route(
        &self,
        site: &CallSite,
        key: &str,
        event: String,
        payload: Value,
        failed: bool,
        answer: &dyn Fn(&IoRequest) -> IoAnswer,
    ) -> DeliveredCompletion {
        if let Some(refused) = self.refused_route(site, key, &event) {
            return DeliveredCompletion { event, payload, failed, result: Err(refused) };
        }
        let mut route = self.begin_route(site, event, payload, failed);
        loop {
            let result = self.post_route(site, &route, answer);
            if let RouteEnd::Done(result) = self.finish_route(site, key, &mut route, result) {
                let RouteRun { event, payload, failed, .. } = route;
                return DeliveredCompletion { event, payload, failed, result };
            }
        }
    }

    /// A host's run of `route`'s event, posted as its row's process's message (EXEC-CONC-1): its asks parked on the host and
    /// answered by `answer`, the poster draining until the run ends.
    fn post_route(&self, site: &CallSite, route: &RouteRun, answer: &dyn Fn(&IoRequest) -> IoAnswer) -> Result<DispatchOutcomes, DispatchError> {
        let program_step = self.route_program_step(site);
        let (start_site, event, payload) = (site.clone(), route.event.clone(), route.payload.clone());
        let start: crate::kernel::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_route_as(&start_site, &event, payload, program_step));
        let dispatch = ViewerDispatch::new(None, None, None, start).naming(&site.trait_name, &route.event).addressed_to(&site.trait_name, &site.entity_id);
        self.post_answered(dispatch, answer)
    }

    /// Post `dispatch` as [`PostTo::Viewer`] posts it, the host's asks answered by `answer` as each parks, until its reply
    /// lands (the embedded server's drive, for a poster that answers in place). Nothing runnable while the reply is out is a
    /// wait on itself, refused.
    pub(crate) fn post_answered(&self, dispatch: ViewerDispatch, answer: &dyn Fn(&IoRequest) -> IoAnswer) -> Result<DispatchOutcomes, DispatchError> {
        let kernel = self.kernel();
        kernel.answer_calls_by_host();
        let Some(token) = kernel.host_token() else {
            return Err(KernelError::Internal("a dispatch was posted to a kernel with no host runner to park its host asks under".to_string()).into());
        };
        let reply = self.post_dispatch(dispatch.asked_by_host(token), PostTo::Viewer);
        loop {
            match kernel.wait_posted(token, &reply, &[]) {
                HostWait::Replied => return reply.wait(),
                HostWait::Idle => return Err(KernelError::SelfWait("the dispatch can never be answered: nothing is runnable on the calling-thread scheduler and it did not ask the host, so its caller would wait on itself (EXEC-CONC-2)".to_string()).into()),
                HostWait::Asking(asked) => {
                    let _off = crate::kernel::scheduler::TurnBudget::off();
                    let replies = kernel.posted_requests(asked).iter().map(|pending| IoReply { id: pending.id, answer: answer(&pending.request) }).collect();
                    kernel.answer_posted(asked, replies);
                }
            }
        }
    }

    /// A completion's route about to run `event` (P-058 L3): the site instance is kept first when a failure route may undo
    /// the run.
    pub(crate) fn begin_route(&self, site: &CallSite, event: String, payload: Value, failed: bool) -> RouteRun {
        let undoable = site.emit.failure.as_ref().is_some_and(|failure| site.emit.success.as_deref() == Some(event.as_str()) && *failure != event);
        let before = undoable.then(|| {
            let mut snapshot = self.snapshot_trait(&site.trait_name, Some(site.entity_id.as_str()));
            if snapshot.state.is_empty() {
                snapshot.state = self.get_initial_state(&site.trait_name).unwrap_or_default();
            }
            snapshot
        });
        RouteRun { event, payload, failed, phase: RoutePhase::First { before, left: None, superseded: false } }
    }

    /// Start the run of `route`'s event on its site's row.
    pub(crate) fn start_route(&self, site: &CallSite, route: &RouteRun) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_route_as(site, &route.event, route.payload.clone(), self.route_program_step(site))
    }

    // EXEC-FIELD-3: routed to a program-wide (`boot`) trait it is the program's own step whoever asked; `@user` stays the asker.
    fn route_program_step(&self, site: &CallSite) -> bool {
        self.program_step() || (!self.effect_executor.environment().is_client() && self.program_wide(&site.trait_name))
    }

    fn start_route_as(&self, site: &CallSite, event: &str, payload: Value, program_step: bool) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_dispatch_as(&site.trait_name, Some(site.entity_id.as_str()), event, payload, None, None, program_step)
    }

    /// The route's run parked or yielded: the site instance as the run left it is kept, when it may be undone.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn route_parked(&self, site: &CallSite, route: &mut RouteRun) {
        if let RoutePhase::First { before: Some(_), left, .. } = &mut route.phase {
            *left = Some(self.snapshot_trait(&site.trait_name, Some(site.entity_id.as_str())));
        }
    }

    /// The route's run goes on: a site instance another step moved since its park is no longer the run's to undo.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn route_resumed(&self, site: &CallSite, route: &mut RouteRun) {
        let RoutePhase::First { left, superseded, .. } = &mut route.phase else { return };
        let Some(left) = left.take() else { return };
        let now = self.snapshot_trait(&site.trait_name, Some(site.entity_id.as_str()));
        if now.state != left.state || now.entity != left.entity {
            *superseded = true;
            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, row = %site.entity_id, event = %route.event, "completion: the site instance was stepped while its route was parked");
        }
    }

    /// A run of `route` ended with `result`: a refused success payload, or a success step whose own effect threw, goes on to
    /// the failure route; anything else is the route's end.
    pub(crate) fn finish_route(&self, site: &CallSite, key: &str, route: &mut RouteRun, result: Result<DispatchOutcomes, DispatchError>) -> RouteEnd {
        let RoutePhase::First { before, superseded, .. } = std::mem::replace(&mut route.phase, RoutePhase::Failure) else {
            return RouteEnd::Done(result);
        };
        let failure = site.emit.failure.clone().filter(|failure| site.emit.success.as_deref() == Some(route.event.as_str()) && *failure != route.event);
        let refused = match &result {
            Err(DispatchError::Kernel(KernelError::PayloadInvalid(refusal))) => Some(refusal.to_string()),
            _ => None,
        };
        if let Some(refusal) = refused {
            // A refused success completion reaches the asker's failure route, whether its own payload or a payload its
            // cascade emits broke a declared contract: the asker always hears an answer (owner 2026-11-12, G-CROSS-581).
            tracing::warn!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                trait_name = %site.trait_name, event = %route.event, refusal = %refusal, routed_to_failure = failure.is_some(),
                "a completion payload broke its route's declared contract",
            );
            let Some(failure) = failure else { return RouteEnd::Done(result) };
            let error = format!("{} was refused: {refusal}", route.event);
            RuntimeKernel::to_failure_route(route, key, failure, error, FailureKind::Invalid);
            return RouteEnd::Again;
        }
        if let Err(error) = &result {
            // Any other end of a success route's run reaches the asker too, as the named end it is (EXEC-CALL-1): a crash
            // is `crashed`, never a warn line the waiting asker cannot hear.
            let kind = error.failure_kind();
            tracing::warn!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                trait_name = %site.trait_name, event = %route.event, error = %error, kind = kind.as_str(), routed_to_failure = failure.is_some(),
                "a completion's success route ended in an error",
            );
            let Some(failure) = failure else { return RouteEnd::Done(result) };
            let text = format!("{} failed: {error}", route.event);
            if let (Some(before), false) = (before, superseded) {
                self.restore_trait(&site.trait_name, Some(site.entity_id.as_str()), before);
            }
            RuntimeKernel::to_failure_route(route, key, failure, text, kind);
            return RouteEnd::Again;
        }
        if let (Ok(outcomes), Some(failure), Some(before)) = (&result, failure, before) {
            // A success step whose own effect threw (EXEC-STEP-7) is undone and the asker hears its failure route from
            // the state it waited in (owner 2026-11-12, G-STD-360); writes already handed to a store stand.
            let thrown = outcomes
                .iter()
                .filter(|(name, _)| *name == site.trait_name)
                .flat_map(|(_, step)| step.effect_results.iter())
                .find(|er| super::completion::is_thrown_failure(er))
                .map(|er| er.error.clone().unwrap_or_default());
            if let Some(error) = thrown {
                if superseded {
                    // Another step moved the instance while the route was parked: undoing would erase that step.
                    tracing::warn!(
                        target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                        trait_name = %site.trait_name, event = %route.event, error = %error,
                        "a completion's success step failed after its instance was stepped by another while it was parked; not undone, routed to its failure route",
                    );
                } else {
                    tracing::warn!(
                        target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                        trait_name = %site.trait_name, event = %route.event, error = %error,
                        "a completion's success step failed; undone and routed to its failure route",
                    );
                    self.restore_trait(&site.trait_name, Some(site.entity_id.as_str()), before);
                }
                let error = format!("{} failed: {error}", route.event);
                RuntimeKernel::to_failure_route(route, key, failure, error, FailureKind::Invalid);
                return RouteEnd::Again;
            }
        }
        RouteEnd::Done(result)
    }
}

/// Which run of a completion's route is in flight (P-058 L3).
enum RoutePhase {
    /// The success route's run, which a failure route may undo: the site instance before it, the instance as the run left
    /// it at its latest park or yield, and whether another step moved the instance while the run was parked.
    First { before: Option<TraitSnapshot>, #[cfg_attr(target_arch = "wasm32", allow(dead_code))] left: Option<TraitSnapshot>, superseded: bool },
    Failure,
}

/// A completion's route across its runs and their turns: the event and payload of the run in flight and whether it is
/// the failure route.
pub(crate) struct RouteRun {
    pub(crate) event: String,
    pub(crate) payload: Value,
    pub(crate) failed: bool,
    phase: RoutePhase,
}

/// What a run of a route came to.
pub(crate) enum RouteEnd {
    Done(Result<DispatchOutcomes, DispatchError>),
    /// The route goes on to its failure route, to be started.
    Again,
}
