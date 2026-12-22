//! A program's own `program/dispatch` of a declared input (EXEC-AGENT-1): the kernel posts it as a message, the asking
//! turn parks until it has ended (EXEC-CONC-9a), and the live items it makes go to the host only to be sent.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::viewer_dispatch::{event_start, PostTo, ViewerDispatch};
use super::{HostRan, RuntimeKernel, Turn};
use crate::effects::executor::SubstrateFailure;
use crate::effects::response::EventResponse;
use crate::resumable::{Asker, DispatchError, DispatchOutcomes, GuestWorkOnce};
use orbital_core_base::agent_ports::AgentPortFailure;
use orbital_core_base::external_inputs::ExternalInput;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// The dispatch a program asked of itself.
struct OwnDispatch {
    address: String,
    trait_name: String,
    event: String,
    payload: Value,
}

impl Turn<'_> {
    /// Dispatch `input` with `payload` as the asking step's viewer, answered `{ ok, emitted }` or `{ ok: false, error }`.
    pub(super) fn dispatch_own(&self, input: ExternalInput, payload: Value) -> Result<Value, AgentPortFailure> {
        let kernel = self
            .kernel().owners
            .program()
            .upgrade()
            .or_else(|| self.kernel().self_ref.read().clone().and_then(|own| own.upgrade()))
            .ok_or_else(|| AgentPortFailure::plain("program/dispatch: this kernel is not shared, so it can send no dispatch".to_string()))?;
        let asker = Asker::new(self.asking_session()).in_context(self.thread_context()).serving(None, self.thread_lineage());
        let own = OwnDispatch {
            address: format!("{}.{}.{}", input.orbital, input.trait_name, input.event),
            trait_name: input.trait_name,
            event: input.event,
            payload,
        };
        // The dispatch runs once, in the work; the asking step runs again once it is answered.
        let work = GuestWorkOnce::asked(Box::new(move |answering, done| {
            let done = super::guests::owed(done);
            let turn = kernel.asked_turn(&asker).answering(answering);
            let row = turn.addressed_dispatch_row(&own.trait_name, &own.event, &own.payload);
            let start = event_start(own.trait_name.clone(), Some(row.clone()), own.event.clone(), own.payload.clone(), None, None, None);
            let dispatch = ViewerDispatch::new(asker.session().map(str::to_string), asker.lineage().cloned(), start)
                .naming(&own.trait_name, &own.event)
                .in_locale(asker.locale());
            let reply = turn.post_dispatch(dispatch, PostTo::Viewer);
            drop(turn);
            reply.when_ready(move |result| done(own_answer(&kernel, &asker, own, &row, result)));
        }));
        self.step_io()
            .guest_work_at("program/dispatch", work, Vec::new(), None, None)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
    }
}

/// What the asker is answered once its dispatch ended with `result`, its live items published first.
fn own_answer(kernel: &Arc<RuntimeKernel>, asker: &Asker, own: OwnDispatch, row: &str, result: Result<DispatchOutcomes, DispatchError>) -> Result<Value, SubstrateFailure> {
    let refused = |message: String| SubstrateFailure { message, errors: Vec::new() };
    let outcomes = result.map_err(|error| refused(error.to_string()))?;
    let response = EventResponse::from_process_results(&outcomes, &own.trait_name, &own.event);
    let turn = kernel.asked_turn(asker);
    let session = turn.thread_session();
    let mut items = kernel.live_items_of(&response, session.as_deref());
    let mut pushed = response.clone();
    kernel.stamp_emitted_sources(&mut pushed);
    turn.seal_outcomes(&mut pushed, &outcomes, None, false);
    kernel.stamp_hops(&mut pushed, &outcomes);
    let ran = HostRan { orbital: None, trait_name: &own.trait_name, event: &own.event, payload: &own.payload, entity_id: Some(row) };
    items.extend(kernel.host_dispatch_item(&ran, pushed, session.as_deref()));
    drop(turn);
    let runner = kernel.owner_runner.read().clone();
    if let Some(runner) = runner.and_then(|runner| runner.upgrade()) {
        runner.publish_live(items);
    }
    let answer = orbital_core_base::value_serialize::to_value(&response)
        .map_err(|e| refused(format!("program/dispatch: the response does not serialize: {e}")))?;
    crate::agent_ports::program_answer("program/dispatch", &[Value::string(own.address), own.payload], answer)
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use crate::effects::LiveBroadcastItem;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::schedule::{RecordedEntry, RecordedMessage, Schedule};
    use crate::kernel::RuntimeKernel;
    use crate::os_host::completion::{answers, KernelCompletionSink};
    use crate::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::{from_json_value, value_to_json};
    use orbital_core_base::sync::Mutex;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    struct Served {
        kernel: Arc<RuntimeKernel>,
        schedule: Arc<Schedule>,
        /// Each batch handed to the host port.
        live: Arc<Mutex<Vec<Vec<LiveBroadcastItem>>>>,
        /// Each substrate ask the host was given: its op and argument count.
        asked: Arc<Mutex<Vec<(String, usize)>>>,
        _sink: Arc<KernelCompletionSink>,
        _handles: Arc<crate::os_host::OsHandles>,
    }

    fn routes() -> serde_json::Value {
        json!({ "emit": { "success": "DONE", "failure": "REFUSED" } })
    }

    fn plain() -> serde_json::Value {
        json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, routes()])
    }

    /// `Asker`'s `GO` runs `effect`; `Desk.Target.HIT` is a declared input that writes a row. The host defers every keyed
    /// ask and fails every other.
    fn served(effect: serde_json::Value, calling_thread: bool) -> Served {
        let program = json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                    { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.got", "@payload"]] }] } },
                { "name": "Target", "linkedEntity": "Note",
                  "emits": [{ "event": "NOTE_SAVED" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "HIT", "input": true, "payloadSchema": [{ "name": "title", "type": "string" }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["persist", "create", "Note", { "title": "@payload.title" }, { "emit": { "success": "NOTE_SAVED" } }]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] });
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default());
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let asks = Arc::clone(&asked);
        let answerer = answers(move |_, request| match request {
            IoRequest::Substrate { op, args, key, .. } => {
                asks.lock().push((op.to_string(), args.len()));
                match key {
                    Some(_) => IoAnswer::ServiceDeferred,
                    None => IoAnswer::Substrate(Err(crate::resumable::GuestWorkOnce::unanswered())),
                }
            }
            _ => IoAnswer::Substrate(Err(crate::resumable::GuestWorkOnce::unanswered())),
        });
        let done = |_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {};
        let live = Arc::new(Mutex::new(Vec::new()));
        let published = Arc::clone(&live);
        let sink = KernelCompletionSink::new(Arc::clone(&kernel), answerer, Arc::new(done)).publishing_live(move |items| published.lock().push(items));
        let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
        let handles = Arc::new(crate::os_host::OsHandles::default());
        handles.completions.set_sink(sink.clone());
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(Arc::clone(&schedule), "program");
        Served { kernel, schedule, live, asked, _sink: sink, _handles: handles }
    }

    /// Dispatch `GO` in `session` and answer what `Asker` stored from its completion, within 5 s.
    fn go(served: &Served, session: Option<&'static str>) -> serde_json::Value {
        let kernel = Arc::clone(&served.kernel);
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let turn = match session {
                Some(session) => kernel.host_turn(Some(session)),
                None => kernel.program_turn(),
            };
            let outcomes = turn.dispatch("Asker", None, "GO", Value::Null).expect("GO dispatches");
            let got = outcomes
                .iter()
                .rev()
                .find(|(_, outcome)| matches!(outcome.event.as_deref(), Some("DONE" | "REFUSED")))
                .map(|(_, outcome)| value_to_json(&outcome.entity_data.to_value())["got"].clone());
            done.send(got.unwrap_or(serde_json::Value::Null)).expect("the test listens");
        });
        answered.recv_timeout(std::time::Duration::from_secs(5)).expect("the asker is answered")
    }

    fn target_ran(served: &Served) -> Vec<RecordedEntry> {
        served.schedule.recorded().into_iter().filter(|entry| entry.message == RecordedMessage::Dispatch && entry.event.as_deref() == Some("HIT")).collect()
    }

    /// The target's dispatch and the asker's resume, once both have ended: a message is recorded after its turn.
    fn target_then_resume(served: &Served) -> (RecordedEntry, RecordedEntry) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let recorded = served.schedule.recorded();
            let target = recorded.iter().find(|entry| entry.message == RecordedMessage::Dispatch && entry.event.as_deref() == Some("HIT"));
            let resume = recorded.iter().find(|entry| entry.message == RecordedMessage::Continue);
            if let (Some(target), Some(resume)) = (target, resume) {
                return (target.clone(), resume.clone());
            }
            assert!(std::time::Instant::now() < deadline, "both messages end: {recorded:?}");
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_programs_own_dispatch_parks_its_asker_and_answers_as_before() {
        for calling_thread in [false, true] {
            let mut processes = Vec::new();
            for session in [None, Some("s1")] {
                let served = served(plain(), calling_thread);
                let got = go(&served, session);
                assert_eq!(got["ok"], json!(true), "{got}");
                assert_eq!(got["emitted"][0]["event"], json!("NOTE_SAVED"), "{got}");
                let (target, resume) = target_then_resume(&served);
                assert_eq!(target.process, resume.process, "the target runs beside its parked asker");
                processes.push(target.process);
            }
            assert_ne!(processes[0], processes[1], "a session's self dispatch runs on the session's process");
        }
    }

    #[test]
    fn a_programs_own_dispatch_never_reaches_the_host_as_a_substrate_ask() {
        let served = served(plain(), false);
        go(&served, None);
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
    }

    #[test]
    fn a_programs_own_dispatch_publishes_its_live_items_once_through_the_host_port() {
        for session in [None, Some("s1")] {
            let served = served(plain(), false);
            go(&served, session);
            let batches = served.live.lock();
            assert_eq!(batches.len(), 1, "one hand-over: {batches:?}");
            let items: Vec<_> = batches[0].iter().map(|item| (item.event.as_str(), item.origin_client_id.as_deref(), item.target)).collect();
            assert_eq!(items, [("NOTE_SAVED", session, crate::effects::LiveTarget::Peers)]);
        }
    }

    #[test]
    fn a_reply_option_on_a_self_dispatch_still_holds_its_reply_wait() {
        let options = json!({ "key": "k1", "emit": { "success": "DONE", "failure": "REFUSED" } });
        let effect = json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, { "reply": { "match": "title", "timeoutMs": 5000 } }, options]);
        let served = served(effect, false);
        go(&served, None);
        assert_eq!(*served.asked.lock(), [("program/dispatch".to_string(), 2)], "the host is asked for the dispatch alone");
        let waiting = served.kernel.reply_gate_keys();
        let waiting: Vec<_> = waiting.iter().map(|key| crate::resumable::program_call_key(key)).collect();
        assert_eq!(waiting, ["k1"], "the reply wait is open under the call's scoped key");
    }

    #[test]
    fn a_self_dispatch_on_a_host_answered_kernel_has_its_targets_service_call_answered_by_the_host() {
        use crate::kernel::viewer_dispatch::{DispatchStart, Notice, PostTo, ViewerDispatch};
        let program = json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [plain()] },
                    { "from": "idle", "to": "idle", "event": "DONE" },
                    { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                { "name": "Target", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "HIT", "input": true, "payloadSchema": [{ "name": "title", "type": "string" }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["call-service", "svc", "work", {}]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] });
        let (finished, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let config = crate::config::KernelConfig {
                service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
                ..Default::default()
            };
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
            kernel.serve_here();
            kernel.answer_calls_by_host();
            kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
            let token = kernel.host_token().expect("a host-answered kernel has a runner");
            let start: DispatchStart = Box::new(|turn| turn.start_dispatch("Asker", None, "GO", Value::Null, None, None));
            let reply = kernel.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start).asked_by_host(token), PostTo::Viewer);
            let (told, heard) = std::sync::mpsc::channel();
            let mut services = 0;
            for _ in 0..8 {
                let told = told.clone();
                kernel
                    .notify_posted(token, reply.landing(), Box::new(move |notice| {
                        let _ = told.send(notice);
                    }))
                    .expect("a host-answered kernel is watched");
                kernel.settle_host_work();
                let notice = heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the dispatch parks or replies");
                let Notice::Asking(asked) = notice else {
                    let _ = finished.send(services);
                    return;
                };
                let replies = kernel
                    .posted_requests(asked)
                    .iter()
                    .map(|pending| crate::resumable::IoReply {
                        id: pending.id,
                        answer: match &pending.request {
                            IoRequest::CallService { .. } => {
                                services += 1;
                                IoAnswer::Service(Ok(Value::Null))
                            }
                            other => crate::resumable::BlockingHost { source: &InMemoryEntityCache::new(), service: None, substrate: None }.answer(other),
                        },
                    })
                    .collect();
                assert!(kernel.answer_posted(asked, replies), "a turn is parked under {asked}");
            }
        });
        let services = result.recv_timeout(std::time::Duration::from_secs(5)).expect("the dispatch ends");
        assert_eq!(services, 1, "the target's call reached the host");
    }

    #[test]
    fn control_a_guest_dispatch_still_goes_to_its_guest() {
        let effect = json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, { "guest": "none" }, routes()]);
        let served = served(effect, false);
        let got = go(&served, None);
        assert!(got["error"].is_string(), "no guest holds the handle: {got}");
        assert_eq!(target_ran(&served), [], "the program's own input does not run");
        assert!(served.live.lock().is_empty());
    }

    #[test]
    fn control_the_request_and_inbound_forms_still_ask_the_host() {
        for (effect, args) in [
            (json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, { "orbital": "Desk", "targetTrait": "Target", "event": "HIT" }, routes()]), 3),
            (json!(["program/dispatch", { "inbound": "h", "body": "{}", "headers": {} }, routes()]), 1),
        ] {
            let served = served(effect, false);
            go(&served, None);
            assert_eq!(*served.asked.lock(), [("program/dispatch".to_string(), args)]);
            assert!(served.live.lock().is_empty());
        }
    }
}
