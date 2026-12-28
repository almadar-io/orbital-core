//! A program's own `program/dispatch` of a declared input (EXEC-AGENT-1): the kernel posts it as a message, the asking
//! turn parks until it has ended (EXEC-CONC-9a), and the live items it makes go to the host only to be sent.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::process::Sender;
use super::viewer_dispatch::{event_start, PostTo, ViewerDispatch};
use super::{HostRan, RuntimeKernel, Turn};
use crate::effects::executor::SubstrateFailure;
use crate::effects::response::EventResponse;
use crate::resumable::{Asker, DispatchError, DispatchOutcomes, GuestReply, GuestWorkOnce};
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
    /// This kernel as the work of a `program/dispatch` holds it.
    pub(super) fn shared_kernel(&self) -> Result<Arc<RuntimeKernel>, AgentPortFailure> {
        self.kernel().owners
            .program()
            .upgrade()
            .or_else(|| self.kernel().self_ref.read().clone().and_then(|own| own.upgrade()))
            .ok_or_else(|| AgentPortFailure::plain("program/dispatch: this kernel is not shared, so it can send no dispatch".to_string()))
    }

    /// Dispatch `input` with `payload` as the asking step's viewer, answered `{ ok, emitted }` or `{ ok: false, error }`.
    pub(super) fn dispatch_own(&self, input: ExternalInput, payload: Value, reply: Option<GuestReply>) -> Result<Value, AgentPortFailure> {
        let kernel = self.shared_kernel()?;
        let context = self.thread_context();
        let tab = context.host().and_then(|host| host.client());
        let asker = Asker::new(self.asking_session()).in_context(context).serving(tab.as_deref(), self.thread_lineage());
        let own = OwnDispatch {
            address: format!("{}.{}.{}", input.orbital, input.trait_name, input.event),
            trait_name: input.trait_name,
            event: input.event,
            payload,
        };
        let call = vec![Value::string(own.address.clone()), own.payload.clone()];
        // Unkeyed, the step waits for the answer; keyed, the answer comes later as the call site's event.
        let sender = if self.step_io().keyed_call() { Sender::DoesNotWait } else { Sender::Waits };
        let origin = self.origin();
        // The dispatch runs once, in the work; the asking step runs again once it is answered.
        let work = GuestWorkOnce::asked(Box::new(move |answering, done| {
            let done = super::guests::owed(done);
            let turn = kernel.asked_turn(&asker).answering(answering);
            let row = turn.addressed_dispatch_row(&own.trait_name, &own.event, &own.payload);
            let start = event_start(own.trait_name.clone(), Some(row.clone()), own.event.clone(), own.payload.clone(), None, None, None);
            let mut dispatch = ViewerDispatch::new(asker.client().or(asker.session()).map(str::to_string), asker.lineage().cloned(), start)
                .in_locale(asker.locale())
                .sent_by(sender, &origin)
                .addressed_to(&own.trait_name, &row);
            dispatch.completes_ask = sender == Sender::DoesNotWait;
            let reply = turn.post_dispatch(dispatch, PostTo::Viewer);
            drop(turn);
            reply.when_ready(move |result| done(own_answer(&kernel, &asker, own, &row, result)));
        }));
        self.step_io()
            .guest_work_replied("program/dispatch", work, call, reply)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
    }
}

/// What the asker is answered once its dispatch ended with `result`, its live items published first.
fn own_answer(kernel: &Arc<RuntimeKernel>, asker: &Asker, own: OwnDispatch, row: &str, result: Result<DispatchOutcomes, DispatchError>) -> Result<Value, SubstrateFailure> {
    let refused = |message: String| SubstrateFailure { message, errors: Vec::new() };
    let outcomes = result.map_err(|error| refused(error.to_string()))?;
    let mut response = EventResponse::from_process_results(&outcomes, &own.trait_name, &own.event);
    // The asker reads the same sealed stubs a host-run dispatch answers.
    kernel.stamp_emitted_sources(&mut response);
    let turn = kernel.asked_turn(asker);
    let session = turn.thread_session();
    let mut pushed = response.clone();
    turn.seal_pushed(&own.trait_name, &mut pushed, &outcomes, session.as_deref());
    turn.withhold_hidden(&mut response, &outcomes, None);
    // A program-wide asker steps in the program session; its live items still come from who asked.
    let tab = asker.client().or(asker.session());
    let ran = HostRan { orbital: None, trait_name: &own.trait_name, event: &own.event, payload: &own.payload, entity_id: Some(row) };
    let items = kernel.live_items_of_completion(&ran, pushed, tab);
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
    use crate::native_host::NativeHost;
    use crate::os_host::completion::KernelCompletionSink;
    use crate::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
    use crate::effects::executor::{SubstrateFailure, SubstrateHandler};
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
        sink: Arc<KernelCompletionSink>,
        _handles: Arc<crate::os_host::OsHandles>,
    }

    struct Recording(Arc<Mutex<Vec<(String, usize)>>>);

    impl SubstrateHandler for Recording {
        fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
            self.0.lock().push((op.to_string(), args.len()));
            Err(crate::resumable::GuestWorkOnce::unanswered())
        }
    }

    fn routes() -> serde_json::Value {
        json!({ "emit": { "success": "DONE", "failure": "REFUSED" } })
    }

    fn plain() -> serde_json::Value {
        json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, routes()])
    }

    /// `Asker`'s `GO` runs `effect`; `Desk.Target.HIT` is a declared input that writes a row. The native host fails every
    /// substrate ask and records it.
    fn served(effect: serde_json::Value, calling_thread: bool) -> Served {
        served_running(vec![effect], json!([["set", "@entity.got", "@payload.value"]]), calling_thread)
    }

    /// A keyed call, whose success route stores the whole completion payload.
    fn served_keyed(effects: Vec<serde_json::Value>) -> Served {
        served_running(effects, json!([["set", "@entity.got", "@payload"]]), false)
    }

    fn keyed(address: &str, key: &str) -> serde_json::Value {
        json!(["program/dispatch", address, { "title": "x" }, { "key": key, "emit": { "success": "DONE", "failure": "REFUSED" } }])
    }

    fn replying(events: &str, timeout_ms: u64) -> serde_json::Value {
        json!(["program/dispatch", "Desk.Target.SAY", { "title": "x" }, { "reply": { "match": "title", "events": [events], "timeoutMs": timeout_ms } }, { "key": "k1", "emit": { "success": "DONE", "failure": "REFUSED" } }])
    }

    fn served_running(effects: Vec<serde_json::Value>, done_effects: serde_json::Value, calling_thread: bool) -> Served {
        let program = json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": effects },
                    { "from": "idle", "to": "idle", "event": "DONE", "effects": done_effects },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.got", "@payload"]] }] } },
                { "name": "Target", "linkedEntity": "Note",
                  "emits": [{ "event": "NOTE_SAVED" }, { "event": "ANSWERED" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "HIT", "input": true, "payloadSchema": [{ "name": "title", "type": "string" }] }, { "key": "SAY", "input": true, "payloadSchema": [{ "name": "title", "type": "string" }] }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "HIT", "effects": [["persist", "create", "Note", { "title": "@payload.title" }, { "emit": { "success": "NOTE_SAVED" } }]] },
                        { "from": "idle", "to": "idle", "event": "SAY", "effects": [["emit", "ANSWERED", { "title": "@payload.title" }]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] });
        serve(&program, calling_thread)
    }

    fn serve(program: &serde_json::Value, calling_thread: bool) -> Served {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config_on(calling_thread));
        kernel.register_schema(from_json_value(program).expect("the program reads")).expect("the program registers");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let handles = Arc::new(crate::os_host::OsHandles::default());
        let answerer = Arc::new(
            NativeHost::new(
                Arc::new(InMemoryEntityCache::new()),
                Arc::new(crate::credentials::Credentials::from_env(Default::default())),
                crate::os_host::OsGrants::default(),
                Arc::clone(&handles),
            )
            .with_substrate(Some(Arc::new(Recording(Arc::clone(&asked))) as Arc<dyn SubstrateHandler>)),
        );
        let done = |_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {};
        let live = Arc::new(Mutex::new(Vec::new()));
        let published = Arc::clone(&live);
        let sink = KernelCompletionSink::new(Arc::clone(&kernel), answerer, Arc::new(done)).publishing_live(move |items| published.lock().push(items));
        let sink = Arc::new(sink);
        handles.completions.set_sink(sink.clone());
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(Arc::clone(&schedule), "program");
        Served { kernel, schedule, live, asked, sink, _handles: handles }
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

    fn got_of(served: &Served, session: Option<&str>) -> serde_json::Value {
        let turn = match session {
            Some(session) => served.kernel.host_turn(Some(session)),
            None => served.kernel.program_turn(),
        };
        value_to_json(&turn.snapshot_trait("Asker", None).entity)["got"].clone()
    }

    /// Wait up to 5 s for the completion of a keyed call of `GO` to be stored.
    fn completed(served: &Served, session: Option<&str>) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            served.kernel.settle_host_work();
            let got = got_of(served, session);
            if !got.is_null() {
                return got;
            }
            assert!(std::time::Instant::now() < deadline, "the keyed call never completed");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn start(served: &Served, session: Option<&str>) {
        let turn = match session {
            Some(session) => served.kernel.host_turn(Some(session)),
            None => served.kernel.program_turn(),
        };
        turn.dispatch("Asker", None, "GO", Value::Null).expect("GO dispatches");
    }

    fn target_ran(served: &Served) -> Vec<RecordedEntry> {
        served.schedule.recorded().into_iter().filter(|entry| entry.message() == RecordedMessage::Dispatch && entry.event() == Some("HIT")).collect()
    }

    /// The target's recorded dispatches, once there is one: a message is recorded after its turn, so its completion can
    /// be stored first.
    fn target_ran_at_least_once(served: &Served) -> Vec<RecordedEntry> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ran = target_ran(served);
            if !ran.is_empty() {
                return ran;
            }
            assert!(std::time::Instant::now() < deadline, "the posted input still runs");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The target's dispatch and the asker's resume, once both have ended: a message is recorded after its turn.
    fn target_then_resume(served: &Served) -> (RecordedEntry, RecordedEntry) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let recorded = served.schedule.recorded();
            let target = recorded.iter().find(|entry| entry.message() == RecordedMessage::Dispatch && entry.event() == Some("HIT"));
            let resume = recorded.iter().find(|entry| entry.message() == RecordedMessage::Continue);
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
            assert_eq!(processes, ["program", "program"], "a boot trait is stepped by its owner, the program, whoever asks");
        }
    }

    /// `Asker`'s `GO` asks for `Desk.Target.<event>`: `HIT` emits a sealed `title`, `SHUT` has a false guard and
    /// `AWAY` has no arm in `Target`'s state.
    fn served_judged(event: &str, keyed_call: bool) -> Served {
        let address = format!("Desk.Target.{event}");
        let (effect, got) = if keyed_call { (keyed(&address, "k1"), "@payload") } else { (json!(["program/dispatch", address, { "title": "x" }, routes()]), "@payload.value") };
        let title = json!([{ "name": "title", "type": "string" }]);
        // Only `jws/verify` makes a `Verified`.
        let jws: serde_json::Value = orbital_core_base::json_value::from_json_str(include_str!("../../../../tests/fixtures/security/jws-verify.json")).expect("the jws fixture reads");
        let verified = json!(["jws/verify", jws["tokens"]["rs256_valid"], jws["keys"], { "issuer": "https://issuer.test", "audience": "app-1" }]);
        let program = json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                    { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", got]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.got", "@payload"]] }] } },
                { "name": "Target", "linkedEntity": "Note",
                  "emits": [{ "event": "SEALED", "payloadSchema": [{ "name": "title", "type": "Verified" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "other" }],
                    "events": [{ "key": "HIT", "input": true, "payloadSchema": title }, { "key": "SHUT", "input": true, "payloadSchema": title }, { "key": "AWAY", "input": true, "payloadSchema": title }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "HIT", "effects": [["let", [["v", verified]], ["emit", "SEALED", { "title": "@v" }]]] },
                        { "from": "idle", "to": "idle", "event": "SHUT", "guard": ["=", "@payload.title", "never"] },
                        { "from": "other", "to": "other", "event": "AWAY" }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] });
        serve(&program, false)
    }

    fn unkeyed_answer(event: &str) -> serde_json::Value {
        go(&served_judged(event, false), None)
    }

    fn keyed_answer(event: &str) -> serde_json::Value {
        let served = served_judged(event, true);
        start(&served, None);
        completed(&served, None)["value"].clone()
    }

    #[test]
    fn a_self_dispatch_a_guard_refuses_answers_guard_rejected() {
        let refused = json!({ "ok": false, "error": "guard-rejected" });
        assert_eq!(unkeyed_answer("SHUT"), refused);
        assert_eq!(keyed_answer("SHUT"), refused);
    }

    #[test]
    fn a_self_dispatch_with_no_transition_answers_no_transition() {
        let refused = json!({ "ok": false, "error": "no transition" });
        assert_eq!(unkeyed_answer("AWAY"), refused);
        assert_eq!(keyed_answer("AWAY"), refused);
    }

    #[test]
    fn control_a_self_dispatch_that_runs_answers_its_emits() {
        for got in [unkeyed_answer("HIT"), keyed_answer("HIT")] {
            assert_eq!(got["ok"], json!(true), "{got}");
            assert_eq!(got["emitted"][0]["event"], json!("SEALED"), "{got}");
        }
    }

    #[test]
    fn a_self_dispatch_answers_its_asker_no_sealed_field() {
        for got in [unkeyed_answer("HIT"), keyed_answer("HIT")] {
            assert_eq!(got["emitted"][0]["payload"]["title"], json!({ "sealed": "Verified" }), "{got}");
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
            for connection in ["s1", "another"] {
                let heard: Vec<_> = batches[0].iter().filter(|item| item.addressed_to(Some(connection))).map(|item| item.event.as_str()).collect();
                assert_eq!(heard, ["NOTE_SAVED"], "{connection} hears the saved row once");
            }
        }
    }

    #[test]
    fn a_reply_option_on_a_self_dispatch_still_holds_its_reply_wait() {
        let options = json!({ "key": "k1", "emit": { "success": "DONE", "failure": "REFUSED" } });
        // No emit answers `NEVER`, so the wait is still open however fast the target runs.
        let effect = json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, { "reply": { "match": "title", "events": ["NEVER"], "timeoutMs": 60000 } }, options]);
        let served = served(effect, false);
        go(&served, None);
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
        let waiting = served.kernel.reply_gate_keys();
        let waiting: Vec<_> = waiting.iter().map(|key| crate::resumable::program_call_key(key)).collect();
        assert_eq!(waiting, ["k1"], "the reply wait is open under the call's scoped key");
    }

    #[test]
    fn a_keyed_self_dispatch_never_reaches_the_host_as_a_substrate_ask() {
        let served = served_keyed(vec![keyed("Desk.Target.HIT", "k1")]);
        start(&served, None);
        completed(&served, None);
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
    }

    #[test]
    fn a_keyed_self_dispatch_runs_the_input_after_the_asker_commits_and_answers_on_the_success_route() {
        let served = served_keyed(vec![keyed("Desk.Target.HIT", "k1")]);
        start(&served, None);
        let got = completed(&served, None);
        assert_eq!(got["key"], json!("k1"), "{got}");
        assert_eq!(got["value"]["ok"], json!(true), "{got}");
        assert_eq!(target_ran_at_least_once(&served).len(), 1);
    }

    #[test]
    fn a_second_keyed_dispatch_under_a_pending_key_fails_already_pending() {
        let served = served_keyed(vec![keyed("Desk.Target.HIT", "k1"), keyed("Desk.Target.HIT", "k1")]);
        let refused = go(&served, None);
        assert!(refused["error"].as_str().unwrap_or_default().contains("already has a completion pending"), "{refused}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !got_of(&served, None)["value"]["ok"].as_bool().unwrap_or(false) {
            assert!(std::time::Instant::now() < deadline, "the first call completes: {}", got_of(&served, None));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(target_ran_at_least_once(&served).len(), 1, "the refused call ran nothing");
    }

    #[test]
    fn a_keyed_replying_self_dispatch_is_held_and_answered_by_the_kernel() {
        let served = served_keyed(vec![replying("ANSWERED", 5000)]);
        start(&served, None);
        let got = completed(&served, None);
        assert_eq!(got["value"]["reply"]["event"], json!("ANSWERED"), "{got}");
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
    }

    #[test]
    fn a_keyed_replying_self_dispatch_with_no_reply_fails_when_its_wait_ends() {
        let served = served_keyed(vec![replying("NEVER", 200)]);
        start(&served, None);
        let got = completed(&served, None);
        assert!(got["error"].as_str().unwrap_or_default().contains("no NEVER for"), "{got}");
    }

    #[test]
    fn a_keyed_self_dispatch_from_a_tabs_dispatch_is_posted_for_that_tab() {
        let served = served_keyed(vec![keyed("Desk.Target.HIT", "k1")]);
        let scope = served.sink.begin_dispatch_for(Some("tab-1"));
        scope.turn(&served.kernel, Some("s1")).dispatch("Asker", None, "GO", Value::Null).expect("GO dispatches");
        completed(&served, None);
        let items: Vec<_> = served.live.lock().iter().flatten().filter(|item| item.event == "NOTE_SAVED").cloned().collect();
        assert!(items.iter().all(|item| item.origin_client_id.as_deref() == Some("tab-1")), "{items:?}");
        for connection in ["tab-1", "another"] {
            assert_eq!(items.iter().filter(|item| item.addressed_to(Some(connection))).count(), 1, "{connection}: {items:?}");
        }
    }

    #[test]
    fn a_keyed_self_dispatch_publishes_its_live_items_once() {
        let served = served_keyed(vec![keyed("Desk.Target.HIT", "k1")]);
        start(&served, None);
        completed(&served, None);
        let saved = served.live.lock().iter().flatten().filter(|item| item.event == "NOTE_SAVED").count();
        assert_eq!(saved, 1);
    }

    #[test]
    fn control_a_cancelled_key_drops_the_outcome() {
        let served = served_keyed(vec![keyed("Desk.Target.HIT", "k1"), json!(["cancel-call", "k1"])]);
        start(&served, None);
        target_ran_at_least_once(&served);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(got_of(&served, None), serde_json::Value::Null);
    }

    /// `Caller.GO` asks for `address` with `{ key, n }`; `PerKey` listens to `Caller`'s `SEND` per `@payload.key`.
    fn served_slots(address: &str) -> Served {
        let program = json!({ "name": "slots", "typeContractVersion": 1, "orbitals": [
            { "name": "CallerOrbital", "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Caller", "linkedEntity": "Call", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "events": [{ "key": "GO" }, { "key": "RELAY", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] }],
                  "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/dispatch", address, { "key": "B", "n": 5 }, routes()]] },
                      { "from": "idle", "to": "idle", "event": "RELAY", "effects": [["emit", "SEND", { "key": "@payload.key", "n": "@payload.n" }]] }] } }] },
            { "name": "SlotOrbital", "entity": { "name": "Slot", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "val", "type": "number", "default": 0 }] },
              "traits": [{ "name": "PerKey", "linkedEntity": "Slot",
                  "listens": [{ "event": "SEND", "triggers": "SEND", "source": { "kind": "orbital", "orbital": "CallerOrbital", "trait": "Caller" }, "key": "@payload.key" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "SEND", "input": true, "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SEND", "effects": [["set", "@entity.val", "@payload.n"]] }] } }] }] });
        serve(&program, false)
    }

    fn val_of(served: &Served, row: &str) -> serde_json::Value {
        value_to_json(&served.kernel.program_turn().snapshot_trait("PerKey", Some(row)).entity)["val"].clone()
    }

    fn run_go(served: &Served) {
        let kernel = Arc::clone(&served.kernel);
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            kernel.program_turn().dispatch("Caller", None, "GO", Value::Null).expect("GO dispatches");
            done.send(()).expect("the test listens");
        });
        ended.recv_timeout(std::time::Duration::from_secs(5)).expect("GO ends");
    }

    #[test]
    fn an_addressed_program_dispatch_to_a_keyed_input_steps_the_row_its_per_listen_names() {
        let served = served_slots("SlotOrbital.PerKey.SEND");
        run_go(&served);
        assert_eq!(val_of(&served, "B"), json!(5));
        assert_ne!(val_of(&served, crate::process_result::RUNTIME_SINGLETON), json!(5), "the default row is untouched");
    }

    #[test]
    fn control_an_addressed_program_dispatch_to_an_input_with_no_per_listen_stays_on_the_singleton() {
        let served = served_slots("CallerOrbital.Caller.RELAY");
        run_go(&served);
        assert_eq!(val_of(&served, "B"), json!(5), "RELAY's own emit still reaches the keyed row through the listen");
    }

    #[test]
    fn a_self_dispatch_on_a_host_answered_kernel_has_its_targets_service_call_answered_by_the_host() {
        use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart, Notice, PostTo, ViewerDispatch};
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
                ..crate::support::config()
            };
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
            kernel.serve_here();
            kernel.answer_calls_by_host();
            kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
            let token = kernel.host_token().expect("a host-answered kernel has a runner");
            let name = DispatchName::Event { trait_name: "Asker".to_string(), event: "GO".to_string() };
            let start = DispatchStart::new(name, |turn| turn.start_dispatch("Asker", None, "GO", Value::Null, None, None));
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
    fn control_the_request_form_still_asks_the_host() {
        let served = served(json!(["program/dispatch", "Desk.Target.HIT", { "title": "x" }, { "orbital": "Desk", "targetTrait": "Target", "event": "HIT" }, routes()]), false);
        go(&served, None);
        assert_eq!(*served.asked.lock(), [("program/dispatch".to_string(), 3)]);
        assert!(served.live.lock().is_empty());
    }

    /// `Asker`'s `GO` runs `effect`; `Who` handles the inbound name `who` with `handler`, in the boot page when `boot`.
    /// `Who`'s `beat` is a `[background]` tick that would answer a delivery left in `waiting`.
    fn served_inbound(effect: serde_json::Value, handler: serde_json::Value, boot: bool) -> Served {
        served_inbound_under(json!({}), effect, handler, boot)
    }

    fn served_inbound_under(grants: serde_json::Value, effect: serde_json::Value, handler: serde_json::Value, boot: bool) -> Served {
        let traits = if boot { json!([{ "ref": "Asker" }, { "ref": "Who" }]) } else { json!([{ "ref": "Asker" }]) };
        let done = if effect[2].get("key").is_some() { "@payload" } else { "@payload.value" };
        let program = json!({ "name": "own", "inbound": ["who"], "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                    { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", done]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.got", "@payload"]] }] } },
                { "name": "Who", "linkedEntity": "Note",
                  "emits": [{ "event": "ANSWERED" }, { "event": "NOTE_SAVED" }],
                  "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "appliesTo": ["waiting"], "effects": [["emit", "ANSWERED", { "status": 200, "body": "late" }]] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }],
                    "events": [{ "key": "WHO", "inbound": { "name": "who", "answers": "ANSWERED" } }],
                    "transitions": [handler] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": traits }],
            "osGrants": grants }] });
        serve(&program, false)
    }

    fn says_who() -> serde_json::Value {
        json!({ "from": "idle", "to": "idle", "event": "WHO", "effects": [["emit", "ANSWERED", { "status": 200, "body": "@user.id" }]] })
    }

    fn deliver_who(client: Option<&str>) -> serde_json::Value {
        let mut ask = json!({ "inbound": "who", "body": "{}", "headers": {} });
        if let Some(client) = client {
            ask["clientId"] = json!(client);
        }
        json!(["program/dispatch", ask, routes()])
    }

    fn sign_in(served: &Served, session: &str, id: &str) {
        served.kernel.host_turn(Some(session)).bind_test_identity(from_json_value(&json!({ "id": id })).expect("a user"));
    }

    #[test]
    fn an_inbound_delivery_is_run_by_the_kernel_and_asks_the_host_nothing() {
        let served = served_inbound(deliver_who(None), says_who(), true);
        let got = go(&served, None);
        assert_eq!(got["status"], json!(200), "{got}");
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
    }

    #[test]
    fn an_inbound_delivery_naming_no_session_runs_as_the_program() {
        for boot in [true, false] {
            let served = served_inbound(deliver_who(None), says_who(), boot);
            sign_in(&served, "s2", "alice");
            let got = go(&served, None);
            assert_eq!(got["body"], json!("anonymous"), "{got}");
        }
    }

    #[test]
    fn an_inbound_delivery_naming_a_session_runs_as_that_viewer() {
        for boot in [true, false] {
            let grants = json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] });
            let served = served_inbound_under(grants, deliver_who(Some("s2")), says_who(), boot);
            sign_in(&served, "s2", "alice");
            let got = go(&served, None);
            assert_eq!(got["body"], json!("alice"), "boot {boot}: {got}");
        }
    }

    #[test]
    fn control_a_sessions_step_cannot_name_the_session_a_delivery_runs_as() {
        let served = served_inbound(deliver_who(Some("s2")), says_who(), false);
        let got = go(&served, Some("s1"));
        assert_eq!(got["kind"], json!("denied"), "{got}");
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
    }

    #[test]
    fn a_keyed_inbound_delivery_answers_the_call_sites_route() {
        let effect = json!(["program/dispatch", { "inbound": "who", "body": "{}", "headers": {} }, { "key": "k1", "emit": { "success": "DONE", "failure": "REFUSED" } }]);
        let served = served_inbound(effect, says_who(), true);
        start(&served, None);
        let got = completed(&served, None);
        assert_eq!((&got["key"], &got["value"]["status"]), (&json!("k1"), &json!(200)), "{got}");
        assert_eq!(*served.asked.lock(), Vec::<(String, usize)>::new());
    }

    /// The inbound hook `Who` runs `hook` on a delivery; its keyed call of `Target` completes as its `DONE`.
    fn served_who(effect: serde_json::Value, hook: serde_json::Value) -> Served {
        let done = if effect[2].get("key").is_some() { "@payload" } else { "@payload.value" };
        let program = json!({ "name": "own", "inbound": ["who"], "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                    { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", done]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.got", "@payload"]] }] } },
                { "name": "Who", "linkedEntity": "Note", "emits": [{ "event": "ANSWERED" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "WHO", "inbound": { "name": "who", "answers": "ANSWERED" } }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "WHO", "effects": hook },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "ANSWERED", { "status": 200, "body": "late" }]] }] } },
                { "name": "Target", "linkedEntity": "Note", "emits": [{ "event": "NOTE_SAVED" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "HIT", "input": true, "payloadSchema": [{ "name": "title", "type": "string" }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["persist", "create", "Note", { "title": "@payload.title" }, { "emit": { "success": "NOTE_SAVED" } }]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Who" }, { "ref": "Target" }] }] }] });
        serve(&program, false)
    }

    #[test]
    fn an_unkeyed_delivery_to_its_own_late_answering_hook_is_refused_as_a_self_wait() {
        let served = served_who(deliver_who(None), json!([keyed("Desk.Target.HIT", "h1")]));
        let got = go(&served, None).to_string();
        assert!(got.contains("EXEC-CONC-14"), "{got}");
        assert!(!target_ran_at_least_once(&served).is_empty(), "the held send still runs");
    }

    #[test]
    fn control_a_keyed_delivery_to_a_late_answering_hook_is_answered() {
        let effect = json!(["program/dispatch", { "inbound": "who", "body": "{}", "headers": {} }, { "key": "k1", "emit": { "success": "DONE", "failure": "REFUSED" } }]);
        let served = served_who(effect, json!([keyed("Desk.Target.HIT", "h1")]));
        start(&served, None);
        let got = completed(&served, None);
        assert_eq!(got["value"]["body"], json!("late"), "{got}");
    }

    #[test]
    fn control_a_hook_that_answers_and_also_sends_a_keyed_dispatch_is_answered_and_the_send_runs() {
        let hook = json!([["emit", "ANSWERED", { "status": 200, "body": "now" }], keyed("Desk.Target.HIT", "h1")]);
        let served = served_who(deliver_who(None), hook);
        let got = go(&served, None);
        assert_eq!(got["status"], json!(200), "{got}");
        assert!(!target_ran_at_least_once(&served).is_empty(), "the send runs");
    }

    #[test]
    fn a_hook_only_a_tick_would_answer_is_answered_inbound_unanswered_at_once() {
        let waits = json!({ "from": "idle", "to": "waiting", "event": "WHO", "effects": [] });
        let got = go(&served_inbound(deliver_who(None), waits, true), None);
        assert_eq!(got["status"], json!(500), "{got}");
        assert!(got["body"].as_str().unwrap_or_default().contains("inbound-unanswered"), "{got}");
    }

    #[test]
    fn a_failing_handler_answers_its_status_on_the_success_route() {
        let fails = json!({ "from": "idle", "to": "idle", "event": "WHO", "effects": [["emit", "ANSWERED", { "status": 403, "body": "no" }]] });
        let got = go(&served_inbound(deliver_who(None), fails, true), None);
        assert_eq!((&got["status"], &got["body"]), (&json!(403), &json!("no")), "{got}");
        let unknown = json!(["program/dispatch", { "inbound": "nobody", "body": "{}", "headers": {} }, routes()]);
        let got = go(&served_inbound(unknown, says_who(), true), None);
        assert_eq!(got["status"], json!(404), "{got}");
    }

    #[test]
    fn control_a_malformed_delivery_takes_the_failure_route() {
        let malformed = json!(["program/dispatch", { "inbound": "who", "verb": "POST" }, routes()]);
        let got = go(&served_inbound(malformed, says_who(), true), None);
        assert!(got.get("status").is_none() && got["error"].is_string(), "{got}");
    }

    #[test]
    fn a_deliverys_live_items_reach_the_host_once() {
        let saves = json!({ "from": "idle", "to": "idle", "event": "WHO", "effects": [
            ["persist", "create", "Note", {}, { "emit": { "success": "NOTE_SAVED" } }],
            ["emit", "ANSWERED", { "status": 200, "body": "saved" }]] });
        let served = served_inbound(deliver_who(None), saves, true);
        go(&served, None);
        assert_eq!(served.live.lock().iter().flatten().filter(|item| item.event == "NOTE_SAVED").count(), 1);
    }

    #[test]
    fn a_deliverys_emit_with_no_write_reaches_no_client() {
        let served = served_inbound(deliver_who(None), says_who(), true);
        go(&served, None);
        let items: Vec<_> = served.live.lock().iter().flatten().cloned().collect();
        assert!(items.is_empty(), "an outside caller's answer is no connection's: {items:?}");
    }
}
