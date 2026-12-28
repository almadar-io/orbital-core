//! A deferred ask's outcome entering the kernel (EXEC-QUEUE-10): the one path a live host's completion sink and a replayed
//! step's scripted answer both take, so a replay mints, budgets and routes exactly as a live host's completion does.

use super::*;
use crate::resumable::{
    completion_event, program_call_key, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoReply,
    IoRequest, Progress,
};
use super::scheduler::{drive, refuse_in_turn, Driven, OnAsk};
use super::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch};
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
        #[cfg(feature = "wire-drivers")]
        self.tls.note_stream_message(key, &outcome);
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
    pub(crate) fn dispatch_route(
        &self,
        site: &CallSite,
        key: &str,
        event: String,
        payload: Value,
        failed: bool,
        answer: &dyn Fn(&IoRequest) -> IoAnswer,
    ) -> DeliveredCompletion {
        if let Err(refused) = refuse_in_turn() {
            return DeliveredCompletion { event, payload, failed, result: Err(refused.into()) };
        }
        if let Some(refused) = self.kernel().refused_route(site, key, &event) {
            return DeliveredCompletion { event, payload, failed, result: Err(refused) };
        }
        let mut route = match self.begin_route(site, event.clone(), payload.clone(), failed) {
            Ok(route) => route,
            Err(refused) => {
                self.kernel().release_refused(site, key, &event);
                return DeliveredCompletion { event, payload, failed, result: Err(refused) };
            }
        };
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
        let program_step = self.program_step();
        let (start_site, event, payload) = (site.clone(), route.event.clone(), route.payload.clone());
        let name = DispatchName::Event { trait_name: site.trait_name.clone(), event: route.event.clone() };
        let start = DispatchStart::new(name, move |turn| turn.start_route_as(&start_site, &event, payload, program_step));
        let dispatch = ViewerDispatch::new(None, None, start).addressed_to(&site.trait_name, &site.entity_id);
        self.post_answered(dispatch, answer)
    }

    /// Post `dispatch` as [`PostTo::Viewer`] posts it, the host's asks answered by `answer` as each parks, until its reply
    /// lands (the embedded server's drive, for a poster that answers in place). Nothing runnable while the reply is out is a
    /// wait on itself, refused.
    pub(crate) fn post_answered(&self, dispatch: ViewerDispatch, answer: &dyn Fn(&IoRequest) -> IoAnswer) -> Result<DispatchOutcomes, DispatchError> {
        let kernel = self.kernel();
        refuse_in_turn()?;
        kernel.answer_calls_by_host();
        let Some(token) = kernel.host_token() else {
            return Err(KernelError::Internal("a dispatch was posted to a kernel with no host runner to park its host asks under".to_string()).into());
        };
        let reply = self.post_dispatch(dispatch.asked_by_host(token), PostTo::Viewer);
        let mut on_ask = |asked| {
            let replies = kernel.posted_requests(asked).iter().map(|pending| IoReply { id: pending.id, answer: answer(&pending.request) }).collect();
            kernel.answer_posted(asked, replies);
            OnAsk::Answered
        };
        match drive(kernel, token, &reply, &mut on_ask)? {
            Driven::Replied => crate::kernel::scheduler::outcome(reply),
            Driven::Idle => {
                kernel.owner_pool().withdraw(&reply);
                Err(KernelError::SelfWait("the dispatch can never be answered: nothing is runnable on the calling-thread scheduler and it did not ask the host, so its caller would wait on itself (EXEC-CONC-2)".to_string()).into())
            }
            Driven::Handed(_) => Err(KernelError::Internal("a poster that answers in place was handed an ask".to_string()).into()),
        }
    }

    /// A completion's route about to run `event` (P-058 L3): the site instance is kept first when a failure route may undo
    /// the run.
    pub(crate) fn begin_route(&self, site: &CallSite, event: String, payload: Value, failed: bool) -> Result<RouteRun, DispatchError> {
        let undoable = site.emit.failure.as_ref().is_some_and(|failure| site.emit.success.as_deref() == Some(event.as_str()) && *failure != event);
        let mut before = undoable.then(|| self.snapshot_trait(&site.trait_name, Some(site.entity_id.as_str())));
        if let Some(snapshot) = before.as_mut().filter(|snapshot| snapshot.state.is_empty()) {
            snapshot.state = self.kernel().initial_state_of(&site.trait_name).map_err(DispatchError::Kernel)?;
        }
        Ok(RouteRun { event, payload, failed, phase: RoutePhase::First {
            before,
            #[cfg(not(target_arch = "wasm32"))]
            left: None,
            superseded: false,
        } })
    }

    /// Start the run of `route`'s event on its site's row.
    pub(crate) fn start_route(&self, site: &CallSite, route: &RouteRun) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        self.start_route_as(site, &route.event, route.payload.clone(), self.program_step())
    }

    fn start_route_as(&self, site: &CallSite, event: &str, payload: Value, program_step: bool) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        if let Some(refusal) = crate::kernel::awaiting_sidecar_refusal(&payload) {
            return Err(DispatchError::Kernel(KernelError::PayloadInvalid(refusal.to_string())));
        }
        self.start_dispatch_as(&site.trait_name, Some(site.entity_id.as_str()), event, payload, Default::default(), program_step)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The route's run parked or yielded: the site instance as the run left it is kept, when it may be undone.
    pub(crate) fn route_parked(&self, site: &CallSite, route: &mut RouteRun) {
        if let RoutePhase::First { before: Some(_), left, .. } = &mut route.phase {
            *left = Some(self.snapshot_trait(&site.trait_name, Some(site.entity_id.as_str())));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The route's run goes on: a site instance another step moved since its park is no longer the run's to undo.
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
        if let Ok(outcomes) = &result {
            let own = || outcomes.iter().filter(|(name, _)| *name == site.trait_name).map(|(_, step)| step);
            if !own().any(|step| step.executed) {
                let reason = if own().any(|step| step.guard_rejected()) { super::hop::HopReason::GuardRejected } else { super::hop::HopReason::NoMatchingTransition };
                tracing::debug!(target: "almadar:trace:delivery", trait_name = %site.trait_name, event = %route.event, reason = reason.as_str(), "completion dropped");
            }
        }
        let RoutePhase::First { before, superseded, .. } = std::mem::replace(&mut route.phase, RoutePhase::Failure) else {
            return RouteEnd::Done(result);
        };
        let failure = site.emit.failure.clone().filter(|failure| site.emit.success.as_deref() == Some(route.event.as_str()) && *failure != route.event);
        let refused = match &result {
            Err(DispatchError::Kernel(KernelError::PayloadInvalid(refusal) | KernelError::KeyRefused { message: refusal, .. })) => Some(refusal.to_string()),
            _ => None,
        };
        if let Some(refusal) = refused {
            // A refused success completion reaches the asker's failure route, whether its own payload or a payload its
            // cascade emits broke a declared contract: the asker always hears an answer (owner 2026-11-12, G-CROSS-581).
            let error = format!("{} was refused: {refusal}", route.event);
            let Some(failure) = failure else {
                // No failure route is declared: the ask ends in the named failure (`kind: invalid`, what a route's
                // `kind` would say) handed to whoever drives the completion, never a warning and a quiet end.
                tracing::error!(
                    target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                    trait_name = %site.trait_name, event = %route.event, key = program_call_key(key), kind = FailureKind::Invalid.as_str(),
                    "{error}; the asker declares no failure route",
                );
                return RouteEnd::Done(Err(DispatchError::Kernel(KernelError::PayloadInvalid(error))));
            };
            tracing::warn!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                trait_name = %site.trait_name, event = %route.event, refusal = %refusal, routed_to_failure = true,
                "a completion payload broke its route's declared contract",
            );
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
    First {
        before: Option<TraitSnapshot>,
        #[cfg(not(target_arch = "wasm32"))]
        left: Option<TraitSnapshot>,
        superseded: bool,
    },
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::resumable::CallRoutes;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;

    fn asker_kernel() -> Arc<RuntimeKernel> {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Asker", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "events": [
                        { "key": "DONE", "name": "Done", "payloadSchema": [{ "name": "n", "type": "number" }] },
                        { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "kind", "type": "string" }, { "name": "key", "type": "string" }] }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "done", "event": "DONE" },
                        { "from": "idle", "to": "failed", "event": "FAILED" }
                    ]
                } }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn site(failure: Option<&str>) -> CallSite {
        CallSite {
            orbital: None,
            trait_name: "Asker".to_string(),
            follow_on: false,
            entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
            emit: CallRoutes { success: Some("DONE".to_string()), failure: failure.map(str::to_string), ..CallRoutes::default() },
        }
    }

    fn row_asks(request: &IoRequest) -> IoAnswer {
        match request {
            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
            other => panic!("the completion asks only for its row, got {other:?}"),
        }
    }

    fn refused_payload() -> Value {
        from_json_value(&serde_json::json!({ "n": "one" })).unwrap()
    }

    #[test]
    fn a_refused_success_payload_with_no_failure_route_ends_the_ask_in_a_named_invalid_failure() {
        let kernel = asker_kernel();
        let delivered = kernel.program_turn().dispatch_route(&site(None), "k1", "DONE".to_string(), refused_payload(), false, &row_asks);
        let Err(error) = delivered.result else { panic!("the refusal ends the ask in an error") };
        assert!(error.to_string().starts_with("DONE was refused:"), "{error}");
        assert_eq!(error.failure_kind(), FailureKind::Invalid);
        assert!(!delivered.failed, "no failure route ran");
    }

    #[test]
    fn control_a_refused_success_payload_with_a_declared_failure_route_fires_that_route() {
        let kernel = asker_kernel();
        let delivered = kernel.program_turn().dispatch_route(&site(Some("FAILED")), "k1", "DONE".to_string(), refused_payload(), false, &row_asks);
        assert_eq!((delivered.event.as_str(), delivered.failed), ("FAILED", true));
        assert!(delivered.result.is_ok(), "{:?}", delivered.result.as_ref().err());
        assert_eq!(delivered.payload.get_path("kind").as_deref().and_then(Value::as_str), Some("invalid"));
    }

    fn completed_with_sidecar(sidecar: serde_json::Value) -> DeliveredCompletion {
        let payload = from_json_value(&serde_json::json!({ "n": 1, "_awaitingInit": sidecar })).unwrap();
        asker_kernel().program_turn().dispatch_route(&site(Some("FAILED")), "k1", "DONE".to_string(), payload, false, &row_asks)
    }

    #[test]
    fn a_completion_whose_awaiting_sidecar_is_malformed_takes_the_failure_route() {
        let delivered = completed_with_sidecar(serde_json::json!("Asker"));
        assert_eq!((delivered.event.as_str(), delivered.failed), ("FAILED", true));
        assert_eq!(delivered.payload.get_path("kind").as_deref().and_then(Value::as_str), Some("invalid"));
        assert_eq!(delivered.payload.get_path("error").as_deref().and_then(Value::as_str), Some("DONE was refused: `_awaitingInit` is a list of trait names"));
    }

    #[test]
    fn control_a_completion_whose_awaiting_sidecar_lists_trait_names_runs_its_route() {
        let delivered = completed_with_sidecar(serde_json::json!(["Asker"]));
        assert_eq!((delivered.event.as_str(), delivered.failed), ("DONE", false));
        assert!(delivered.result.is_ok(), "{:?}", delivered.result.as_ref().err());
    }

    /// `DONE` posted to the asker.
    fn done() -> ViewerDispatch {
        let payload = from_json_value(&serde_json::json!({ "n": 1 })).unwrap();
        let start = crate::kernel::viewer_dispatch::event_start("Asker".to_string(), None, "DONE".to_string(), payload, None, None, None);
        ViewerDispatch::new(None, None, start)
    }

    fn asker_state(kernel: &RuntimeKernel) -> String {
        kernel.program_turn().snapshot_trait("Asker", Some(crate::process_result::RUNTIME_SINGLETON)).state
    }

    // EXEC-CONC-14
    #[test]
    fn a_posted_dispatch_refused_as_a_self_wait_is_withdrawn_and_never_runs() {
        let kernel = asker_kernel();
        let held = kernel.program_turn().hold_parked_owner(None).expect("the program's process is held");
        let ran = kernel.program_turn().post_answered(done(), &row_asks).map(drop).map_err(|e| e.to_string());
        let error = ran.expect_err("nothing can run the held program");
        assert!(error.contains("can never be answered"), "{error}");
        assert_eq!(kernel.waiting_messages(), 0, "the refused dispatch is still queued");
        drop(held);
        kernel.settle_host_work();
        assert!(matches!(asker_state(&kernel).as_str(), "" | "idle"), "the refused dispatch ran later");
    }

    #[test]
    fn control_a_posted_dispatch_not_yet_runnable_stays_queued_and_runs_later() {
        let kernel = asker_kernel();
        let held = kernel.program_turn().hold_parked_owner(None).expect("the program's process is held");
        let reply = kernel.program_turn().post_dispatch(done(), PostTo::Viewer);
        kernel.settle_host_work();
        assert_eq!((kernel.waiting_messages(), reply.ready()), (1, false));
        drop(held);
        kernel.settle_host_work();
        assert_eq!(asker_state(&kernel), "done");
        reply.wait().expect("the queued dispatch ran");
    }

    /// What a route's run came to, then the site's state and the turns left asking the host once everything posted ran.
    type Routed = (Result<(), String>, String, usize);

    /// A route with a declared failure route, driven from the test's thread or from inside a turn.
    fn routed(from_a_turn: bool) -> Routed {
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = asker_kernel();
            kernel.serve_here();
            kernel.answer_calls_by_host();
            let run = |turn: &crate::kernel::Turn<'_>| {
                let payload = from_json_value(&serde_json::json!({ "n": 1 })).unwrap();
                turn.dispatch_route(&site(Some("FAILED")), "k1", "DONE".to_string(), payload, false, &row_asks).result.map(drop).map_err(|e| e.to_string())
            };
            let result = if from_a_turn {
                let (inner, ran) = std::sync::mpsc::channel();
                let name = DispatchName::Event { trait_name: "Asker".to_string(), event: "DONE".to_string() };
                let start = DispatchStart::new(name, move |turn| {
                    inner.send(run(turn)).unwrap();
                    Err(DispatchError::Down(crate::kernel::call::Down::NoReply))
                });
                let _outer = kernel.program_turn().post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait();
                ran.recv().unwrap()
            } else {
                run(&kernel.program_turn())
            };
            kernel.settle_host_work();
            let state = kernel.program_turn().snapshot_trait("Asker", Some(crate::process_result::RUNTIME_SINGLETON)).state;
            let asking = kernel.host_runner().expect("a host-answered kernel has a runner").asking_tokens().len();
            told.send((result, state, asking)).unwrap();
        });
        heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the drive hung or its thread died")
    }

    #[test]
    fn a_dispatch_route_driven_inside_a_turn_is_refused_and_posts_nothing() {
        let (result, state, asking) = routed(true);
        let error = result.expect_err("a drive entered inside a turn");
        assert!(error.contains("a host drive was entered from inside a turn"), "{error}");
        assert!(matches!(state.as_str(), "" | "idle"), "the site instance moved to {state}");
        assert_eq!(asking, 0, "a route was posted");
    }

    #[test]
    fn control_a_dispatch_route_driven_by_a_host_thread_steps_its_site() {
        assert_eq!(routed(false), (Ok(()), "done".to_string(), 0));
    }

    #[test]
    fn a_route_of_an_unknown_trait_is_refused_by_name() {
        let kernel = asker_kernel();
        let unknown = CallSite { trait_name: "Nope".to_string(), ..site(Some("FAILED")) };
        let begun = kernel.program_turn().begin_route(&unknown, "DONE".to_string(), Value::Null, false);
        assert!(matches!(begun, Err(DispatchError::Kernel(KernelError::TraitNotFound(name))) if name == "Nope"));
    }

    #[test]
    fn control_a_route_of_a_registered_trait_begins() {
        let kernel = asker_kernel();
        let begun = kernel.program_turn().begin_route(&site(Some("FAILED")), "DONE".to_string(), Value::Null, false);
        assert!(begun.is_ok());
    }

    /// A kernel whose boot page's `Booter` creates `@create server` rows.
    fn booting_kernel(store: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "access_waivers": { "create_server": "the program's own rows" }, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Booter", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "DONE", "effects": [["persist", "create", "Note", { "id": "n1" }]] }] } }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Booter" }] }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn booter_site() -> CallSite {
        CallSite { trait_name: "Booter".to_string(), ..site(None) }
    }

    /// `Booter`'s completion, started on `turn`: its row write parks on the store.
    fn booter_completion(turn: &crate::kernel::Turn<'_>) -> Progress<DispatchOutcomes> {
        let route = turn.begin_route(&booter_site(), "DONE".to_string(), Value::Null, false).expect("Booter's route begins");
        turn.start_route(&booter_site(), &route).expect("Booter's route starts")
    }

    /// Whether the started completion was refused its `@create server` row, the store answering its asks.
    fn booter_completion_denied(kernel: &RuntimeKernel, store: Arc<dyn EntitySource>, started: Progress<DispatchOutcomes>) -> bool {
        let host = crate::native_host::NativeHost::new(
            store,
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            Arc::new(crate::os_host::OsHandles::default()),
        );
        let outcomes = crate::resumable::drive_blocking(kernel, started, &|request| host.answer(&crate::kernel::Answering::outside(), request))
            .expect("Booter's route runs to its end");
        let ran: Vec<_> = outcomes.iter().flat_map(|(_, result)| result.effect_results.iter()).collect();
        assert!(!ran.is_empty(), "DONE ran no effect: {outcomes:?}");
        ran.iter().any(|effect| effect.code == Some(crate::effects::response::ServerEffectCode::Denied))
    }

    /// `Booter`'s completion resumed in the program session for the asker `tab-1`.
    fn asked_completion_denied(program_step: bool) -> bool {
        let store: Arc<dyn EntitySource> = Arc::new(InMemoryEntityCache::new());
        let kernel = booting_kernel(store.clone());
        let turn = kernel.program_turn();
        let started = {
            let asked = turn.thread_context().resumed_as(None, Some(Arc::from("tab-1")), program_step, false, false);
            let _resumed = turn.enter_context(&asked);
            booter_completion(&turn)
        };
        booter_completion_denied(&kernel, store, started)
    }

    #[test]
    fn r3_a_completion_for_an_asker_is_not_a_program_step() {
        assert!(asked_completion_denied(false));
    }

    #[test]
    fn control_a_program_steps_completion_for_an_asker_is_a_program_step() {
        assert!(!asked_completion_denied(true));
    }

    #[test]
    fn a_signed_out_visitors_keyed_completion_on_a_guest_boot_trait_is_not_a_program_step() {
        let store: Arc<dyn EntitySource> = Arc::new(InMemoryEntityCache::new());
        let kernel = booting_kernel(store.clone());
        let turn = kernel.program_turn();
        let started = {
            let viewer = turn.host_viewer(None);
            let _visitor = turn.enter_host_viewer(&viewer);
            booter_completion(&turn)
        };
        assert!(booter_completion_denied(&kernel, store, started));
    }

    #[test]
    fn control_a_program_steps_keyed_completion_on_a_guest_boot_trait_is_a_program_step() {
        let store: Arc<dyn EntitySource> = Arc::new(InMemoryEntityCache::new());
        let kernel = booting_kernel(store.clone());
        let turn = kernel.program_turn();
        let started = {
            let _program = turn.enter_program_step(true);
            booter_completion(&turn)
        };
        assert!(!booter_completion_denied(&kernel, store, started));
    }
}
