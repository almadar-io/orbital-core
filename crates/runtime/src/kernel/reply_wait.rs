//! `program/dispatch { reply }` (EXEC-CONC-7, EXEC-AGENT-1): a keyed call waiting for an outcome the program it dispatched
//! into reaches later, in any of its dispatches, is answered by the first emit whose payload carries the same match value:
//! one of `events`, or with none named, any emit that is not itself a declared input (a later answer, never a request). Nothing blocks: the host runs the dispatch alone, and the kernel holds its
//! answer until the reply is offered or the wait runs out.

use super::call::{CallSlot, Callee};
pub use super::call::Down;
use super::RuntimeKernel;
use crate::effects::response::EventResponse;
use crate::process_result::ProcessEventResult;
use crate::resumable::IoRequest;
pub use crate::resumable::GuestReply;
use orbital_core_base::inbound::{InboundAnswer, InboundRoute};
use super::rare::Rare;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// The event and payload a waiting call was answered with.
type Replied = (String, Value);

/// Takes the call's settled answer, `Ok` for its success route and `Err` for its failure route.
type Resume = Box<dyn FnOnce(Result<Value, Value>) + Send>;

/// A `program/dispatch { reply }` call's wait, keyed by the call's host key. Its route is taken once the host's answer
/// and the reply are both here.
pub(crate) struct CallGate {
    key: String,
    wanted: GuestReply,
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    replied: Option<Result<Replied, String>>,
    parked: Option<(Value, Resume)>,
    finished: bool,
    enrolled: Vec<Enrolled>,
    /// Set for a wait a host's wake ends (the embedded kernel), in epoch milliseconds of the kernel's clock.
    due_ms: Option<f64>,
}

/// What a table holds a call's wait for: the kernel that opened the call holds its key, the kernel it dispatched into is
/// offered the replies, and for a self dispatch they are one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateSide {
    Own,
    Offers,
    Holds,
}

impl CallGate {
    fn finished(&self) -> bool {
        self.state.lock().finished
    }

    fn close(&self) {
        let (parked, enrolled) = {
            let mut state = self.state.lock();
            state.finished = true;
            (state.parked.take(), std::mem::take(&mut state.enrolled))
        };
        drop((parked, enrolled));
    }

    /// The host's answer to the dispatch: handed back when the route can be taken now, else kept with `resume` until the
    /// reply comes. A failed dispatch waits for nothing.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn answered(self: &Arc<Self>, outcome: Result<Value, Value>, resume: Resume) -> Option<Result<Value, Value>> {
        self.answer_until(outcome, None, resume)
    }

    /// [`Self::answered`] for a host that runs no kernel thread: the wait runs out at a wake, and `resume` runs on the
    /// thread that ends it.
    fn answered_for_host(self: &Arc<Self>, outcome: Result<Value, Value>, now_ms: f64, resume: Resume) -> Option<Result<Value, Value>> {
        self.answer_until(outcome, Some(now_ms + self.wanted.timeout_ms as f64), resume)
    }

    fn answer_until(self: &Arc<Self>, outcome: Result<Value, Value>, due_ms: Option<f64>, resume: Resume) -> Option<Result<Value, Value>> {
        let answer = match outcome {
            Ok(answer) => answer,
            Err(failed) => {
                self.close();
                return Some(Err(failed));
            }
        };
        let replied = {
            let mut state = self.state.lock();
            if state.finished {
                return Some(Ok(answer));
            }
            match state.replied.clone() {
                Some(replied) => replied,
                None => {
                    state.parked = Some((answer, resume));
                    state.due_ms = due_ms;
                    drop(state);
                    if due_ms.is_none() {
                        self.arm();
                    }
                    return None;
                }
            }
        };
        self.close();
        Some(settled(answer, replied))
    }

    /// The reply, or why none will come; the first one stands.
    pub(crate) fn replied(self: &Arc<Self>, replied: Result<Replied, String>) {
        let (answer, resume, enrolled, here) = {
            let mut state = self.state.lock();
            if state.finished || state.replied.is_some() {
                return;
            }
            state.replied = Some(replied.clone());
            let Some((answer, resume)) = state.parked.take() else { return };
            state.finished = true;
            (answer, resume, std::mem::take(&mut state.enrolled), state.due_ms.is_some())
        };
        // The wait stays in its tables until the route is taken, so the program never reads as idle in between.
        let job = move || {
            resume(settled(answer, replied));
            drop(enrolled);
        };
        if here {
            job();
            return;
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Err(error) = crate::os_host::workers::Workers::shared().submit(job) {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, error = %error, "a reply's route could not be started");
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        job();
    }

    /// The kernel's clock reached the end of the wait.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn ran_out(self: &Arc<Self>) {
        let ran_out = timed_out(&self.wanted);
        self.replied(Err(ran_out));
    }

    /// The wait runs on the kernel's clock, from the moment the dispatch has answered.
    fn arm(self: &Arc<Self>) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        {
            let gate = Arc::downgrade(self);
            super::scheduler::clock::Clock::shared().after(std::time::Duration::from_millis(self.wanted.timeout_ms), super::scheduler::clock::Timer::Reply(gate));
        }
    }
}

fn timed_out(wanted: &GuestReply) -> String {
    let names = if wanted.events.is_empty() { "answer".to_string() } else { wanted.events.join(" or ") };
    let value = match &wanted.value {
        Value::String(text) => text.to_string(),
        other => orbital_core_base::json_value::value_to_json(other).to_string(),
    };
    format!("program/dispatch: no {names} for {} {value} within {} ms", wanted.field, wanted.timeout_ms)
}

/// The answer carrying its reply as `reply: { event, payload }`, or the failure of a wait that got none.
fn settled(mut answer: Value, replied: Result<Replied, String>) -> Result<Value, Value> {
    match replied {
        Ok((event, payload)) => {
            if let Value::Object(fields) = &mut answer {
                let mut reply = orbital_core_base::value::ValueMap::default();
                reply.insert("event".into(), Value::string(event));
                reply.insert("payload".into(), payload);
                fields.insert("reply".into(), Value::object(reply));
            }
            Ok(answer)
        }
        Err(message) => Err(crate::agent_ports::failure_payload(&crate::effects::executor::SubstrateFailure { message, errors: Vec::new() })),
    }
}

/// An inbound delivery's wait (EXEC-INBOUND-1): the answer is the handler trait's emit of its answer event in a dispatch
/// of the delivery's own chain (begun in its lineage, a tick it armed included); what those dispatches failed with is
/// kept for the answer given when none answers.
pub(crate) struct InboundWaiter {
    pub(super) route: InboundRoute,
    lineage: Arc<super::mount_barrier::MountLineage>,
    pub(super) slot: Arc<CallSlot<InboundAnswer>>,
    callee: Mutex<Option<Callee<InboundAnswer>>>,
    pub(super) failures: Mutex<Vec<String>>,
}

impl InboundWaiter {
    fn offer(&self, outcomes: &[(String, ProcessEventResult)], chain: Option<&Arc<super::mount_barrier::MountLineage>>) {
        if !chain.is_some_and(|chain| Arc::ptr_eq(chain, &self.lineage)) {
            return;
        }
        match RuntimeKernel::inbound_late_answer(&self.route, outcomes) {
            Some(answer) => {
                let callee = self.callee.lock().take();
                if let Some(callee) = callee {
                    callee.answer(Ok(answer));
                }
            }
            None => self.failures.lock().extend(RuntimeKernel::cascade_failures(outcomes)),
        }
    }
}

/// What the kernel's table of waiting calls holds: held in the guest kernel's table, so the guest ending (closed, its
/// kernel dropped) ends its calls.
pub(crate) enum ReplyWaiter {
    Call(Arc<CallGate>, GateSide),
    Inbound(Arc<InboundWaiter>),
}

/// A registration in the table; dropping it unregisters the wait, whether it was answered, timed out or its dispatch failed.
pub(super) struct Enrolled {
    entry: Arc<ReplyWaiter>,
    waiters: Arc<Rare<Vec<Arc<ReplyWaiter>>>>,
}

impl Drop for Enrolled {
    fn drop(&mut self) {
        self.waiters.write().retain(|w| !Arc::ptr_eq(w, &self.entry));
    }
}

impl RuntimeKernel {
    fn enroll(&self, entry: ReplyWaiter) -> Enrolled {
        let entry = Arc::new(entry);
        self.reply_waiters.write().push(Arc::clone(&entry));
        Enrolled { entry, waiters: Arc::clone(&self.reply_waiters) }
    }

    /// Hold the keyed call `key`, made on this kernel, until `offering` emits its reply. Registered before the host runs
    /// the dispatch, so a reply the dispatch's own cascade emits is not missed.
    pub(crate) fn hold_reply(&self, offering: &RuntimeKernel, key: &str, wanted: GuestReply) -> Arc<CallGate> {
        tracing::debug!(target: "almadar:runtime:reply-wait", key, field = %wanted.field, value = ?wanted.value, "reply:await");
        let gate = Arc::new(CallGate { key: key.to_string(), wanted, state: Mutex::new(GateState::default()) });
        let enrolled = if std::ptr::eq(self, offering) {
            vec![self.enroll(ReplyWaiter::Call(Arc::clone(&gate), GateSide::Own))]
        } else {
            vec![
                offering.enroll(ReplyWaiter::Call(Arc::clone(&gate), GateSide::Offers)),
                self.enroll(ReplyWaiter::Call(Arc::clone(&gate), GateSide::Holds)),
            ]
        };
        gate.state.lock().enrolled = enrolled;
        gate
    }

    fn call_gates(&self, sides: &[GateSide]) -> Vec<Arc<CallGate>> {
        if self.reply_waiters.is_empty() {
            return Vec::new();
        }
        self.reply_waiters
            .read()
            .iter()
            .filter_map(|waiter| match &**waiter {
                ReplyWaiter::Call(gate, side) if sides.contains(side) => Some(Arc::clone(gate)),
                _ => None,
            })
            .collect()
    }

    /// The wait still open for this kernel's call `key`.
    pub(crate) fn reply_gate(&self, key: &str) -> Option<Arc<CallGate>> {
        self.call_gates(&[GateSide::Own, GateSide::Holds]).into_iter().find(|gate| gate.key == key && !gate.finished())
    }

    /// End each host-woken wait whose time has come, by the kernel's clock.
    pub(crate) fn expire_host_reply_waits(&self) {
        let now = self.clock_now();
        for gate in self.call_gates(&[GateSide::Own, GateSide::Holds]) {
            let ran_out = {
                let state = gate.state.lock();
                !state.finished && state.due_ms.is_some_and(|due| due <= now)
            };
            if ran_out {
                gate.replied(Err(timed_out(&gate.wanted)));
            }
        }
    }

    /// [`CallGate::answered_for_host`] on this kernel's clock. A wait it parks is a new due instant: off a draining
    /// thread the host is told here, and a host door compares it as it leaves.
    pub(crate) fn answer_host_wait(&self, gate: &Arc<CallGate>, outcome: Result<Value, Value>, resume: Resume) -> Option<Result<Value, Value>> {
        let answered = gate.answered_for_host(outcome, self.clock_now(), resume);
        if answered.is_none() {
            self.tell_earlier_wake();
        }
        answered
    }

    /// The earliest instant a host-woken wait runs out, epoch milliseconds: a table read.
    pub(super) fn earliest_host_reply_due_ms(&self) -> Option<f64> {
        self.call_gates(&[GateSide::Own, GateSide::Holds])
            .iter()
            .filter_map(|gate| {
                let state = gate.state.lock();
                if state.finished { None } else { state.due_ms }
            })
            .reduce(f64::min)
    }

    /// How long until the next host-woken wait runs out.
    pub(crate) fn next_host_reply_due_in_ms(&self) -> Option<u64> {
        let now = self.clock_now();
        self.earliest_host_reply_due_ms().map(|due| (due - now).max(0.0).ceil() as u64)
    }

    /// The call `key` was cancelled or never deferred: its wait goes, routing nothing.
    pub(crate) fn drop_reply_gate(&self, key: &str) -> bool {
        let gate = self.reply_gate(key);
        if let Some(gate) = &gate {
            gate.close();
        }
        gate.is_some()
    }

    /// The keys of this kernel's calls still waiting, a route being taken included.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn reply_gate_keys(&self) -> Vec<String> {
        self.call_gates(&[GateSide::Own, GateSide::Holds]).iter().map(|gate| gate.key.clone()).collect()
    }

    /// Register the wait for `route`'s answer before its delivery starts, so an answer emitted by the delivery's own
    /// cascade is not missed.
    pub(super) fn await_inbound_reply(&self, route: &InboundRoute, lineage: Arc<super::mount_barrier::MountLineage>) -> (Arc<InboundWaiter>, Enrolled) {
        let slot = Arc::new(CallSlot::new(format!("inbound {}", route.trait_name), self.program_turn().call_landing(|| route.answer.clone())));
        let callee = Callee::new(Arc::clone(&slot), "the kernel ended before the hook was answered", "the hook's step panicked before it answered");
        let waiter = Arc::new(InboundWaiter { route: route.clone(), lineage, slot, callee: Mutex::new(Some(callee)), failures: Mutex::new(Vec::new()) });
        let enrolled = self.enroll(ReplyWaiter::Inbound(Arc::clone(&waiter)));
        (waiter, enrolled)
    }

    /// A deferred completion of a dispatch failed: every delivery waiting for its answer carries it into its unanswered answer.
    pub fn note_inbound_failure(&self, message: &str) {
        if self.reply_waiters.is_empty() {
            return;
        }
        let waiters = self.reply_waiters.read().clone();
        for waiter in waiters {
            if let ReplyWaiter::Inbound(inbound) = &*waiter {
                inbound.failures.lock().push(message.to_string());
            }
        }
    }

    /// The guest `name` was closed: every call waiting for its reply ends naming it.
    pub(crate) fn end_reply_waits(&self, name: &str) {
        for gate in self.call_gates(&[GateSide::Own, GateSide::Offers]) {
            gate.replied(Err(format!("program/dispatch: the guest {name} was closed before it replied")));
        }
    }

    /// The program was registered again: every call waiting for a reply or an answer ends with `down`.
    pub(crate) fn end_all_reply_waits(&self, down: &Down) {
        let waiters = self.reply_waiters.read().clone();
        for waiter in waiters {
            match &*waiter {
                ReplyWaiter::Call(gate, _) => gate.replied(Err(format!("program/dispatch: {down}"))),
                ReplyWaiter::Inbound(inbound) => {
                    let callee = inbound.callee.lock().take();
                    if let Some(callee) = callee {
                        callee.answer(Err(down.clone()));
                    }
                }
            }
        }
    }

    /// Offer what a finished dispatch emitted to the waiting calls; a sealed field reaches the caller as its stub. `chain`
    /// is the delivery lineage the dispatch was begun in.
    pub(super) fn offer_replies(&self, outcomes: &[(String, ProcessEventResult)], chain: Option<&Arc<super::mount_barrier::MountLineage>>) {
        if tracing::enabled!(target: "almadar:runtime:reply-wait", tracing::Level::DEBUG) {
            let response = EventResponse::from_process_results(outcomes, "", "");
            let keyed: Vec<_> = response.emitted_events.iter().filter_map(|e| e.payload.as_ref().and_then(|p| p.get("key")).map(|k| (e.event.clone(), k.clone()))).collect();
            if !keyed.is_empty() {
                tracing::debug!(target: "almadar:runtime:reply-wait", waiters = self.reply_waiters.read().len(), emitted = ?keyed, "reply:offer");
            }
        }
        if self.reply_waiters.is_empty() {
            return;
        }
        let waiters = self.reply_waiters.read().clone();
        let mut calls = Vec::new();
        for waiter in &waiters {
            match &**waiter {
                ReplyWaiter::Inbound(inbound) => inbound.offer(outcomes, chain),
                ReplyWaiter::Call(gate, GateSide::Own | GateSide::Offers) => calls.push(gate),
                ReplyWaiter::Call(_, GateSide::Holds) => {}
            }
        }
        if calls.is_empty() {
            return;
        }
        let response = EventResponse::from_process_results(outcomes, "", "");
        let inputs: std::collections::HashSet<String> = self.external_inputs().into_iter().map(|input| input.event).collect();
        for emitted in &response.emitted_events {
            let Some(payload) = emitted.payload.as_ref() else { continue };
            for gate in &calls {
                let wanted = &gate.wanted;
                let named = if wanted.events.is_empty() { !inputs.contains(&emitted.event) } else { wanted.events.contains(&emitted.event) };
                if !named || payload.get(wanted.field.as_str()) != Some(&wanted.value) {
                    continue;
                }
                let mut seen = Some(payload.clone());
                if let Some(trait_name) = emitted.source.as_ref().and_then(|source| source.r#trait.as_deref()) {
                    self.redact_sealed_payload(trait_name, &emitted.event, &mut seen);
                }
                gate.replied(Ok((emitted.event.clone(), seen.unwrap_or(Value::Null))));
            }
        }
    }
}

/// A `program/dispatch { reply }` ask: what it waits for, the guest kernel that emits the reply (`None`: the asking one),
/// and the ask its host is given, the dispatch alone.
pub(crate) fn reply_ask(request: &IoRequest) -> Option<(GuestReply, Option<Arc<RuntimeKernel>>, IoRequest)> {
    match request {
        IoRequest::Substrate { op, args, .. } if *op == "program/dispatch" => {
            let [_, payload, Value::Object(options)] = args.as_slice() else { return None };
            let Some(Value::Object(reply)) = options.get("reply") else { return None };
            let wanted = dispatch_reply(reply, payload).ok()?;
            let rest: orbital_core_base::value::ValueMap = options.iter().filter(|(key, _)| key.as_str() != "reply").map(|(k, v)| (k.clone(), v.clone())).collect();
            let mut alone = request.clone();
            if let IoRequest::Substrate { args, .. } = &mut alone {
                args.pop();
                if !rest.is_empty() {
                    args.push(Value::object(rest));
                }
            }
            Some((wanted, None, alone))
        }
        IoRequest::Guest { reply: Some(wanted), kernel, .. } => {
            let mut alone = request.clone();
            if let IoRequest::Guest { reply, .. } = &mut alone {
                *reply = None;
            }
            Some((wanted.clone(), kernel.0.as_ref().map(|session| Arc::clone(&session.kernel)), alone))
        }
        IoRequest::GuestWork { reply: Some(wanted), .. } => {
            let mut alone = request.clone();
            if let IoRequest::GuestWork { reply, .. } = &mut alone {
                *reply = None;
            }
            Some((wanted.clone(), None, alone))
        }
        _ => None,
    }
}

/// The wait `reply` asks for over the dispatched `payload`: `match` names the payload field whose value the answer carries
/// back, `timeoutMs` how long to wait, `events` (optional) the events that answer.
pub fn dispatch_reply(reply: &orbital_core_base::value::ValueMap, payload: &Value) -> Result<GuestReply, String> {
    let field = match reply.get("match") {
        Some(Value::String(field)) if !field.is_empty() => field.to_string(),
        _ => return Err("program/dispatch: reply.match names the payload field the reply carries back".to_string()),
    };
    let timeout_ms = match reply.get("timeoutMs").and_then(Value::as_number) {
        Some(ms) if ms > 0.0 => ms as u64,
        _ => return Err("program/dispatch: reply.timeoutMs is how long to wait, in milliseconds".to_string()),
    };
    let events: Vec<String> = match reply.get("events") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(events)) if !events.is_empty() && events.view().iter().all(|e| matches!(e.as_ref(), Value::String(s) if !s.is_empty())) => {
            events.view().iter().filter_map(|e| e.as_str().map(str::to_string)).collect()
        }
        Some(_) => return Err("program/dispatch: reply.events, when given, names the events that answer the call".to_string()),
    };
    let value = match payload.get(field.as_str()) {
        Some(value) if !matches!(value, Value::Null) => value.clone(),
        _ => return Err(format!("program/dispatch: the payload carries no {field} for the reply to match")),
    };
    Ok(GuestReply { events, field, value, timeout_ms })
}
