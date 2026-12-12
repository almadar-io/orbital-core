//! `program/dispatch { reply }` (EXEC-CONC-7, EXEC-AGENT-1): a keyed call waiting for an outcome the program it dispatched
//! into reaches later, in any of its dispatches, is answered by the first emit whose payload carries the same match value:
//! one of `events`, or with none named, any emit that is not itself a declared input (the call's answers, never a request
//! the module forwards with the same key).

use super::call::{CallSlot, Callee};
pub use super::call::Down;
use super::RuntimeKernel;
use crate::effects::response::EventResponse;
use crate::process_result::ProcessEventResult;
pub use crate::resumable::GuestReply;
use orbital_core_base::inbound::{InboundAnswer, InboundRoute};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// The event and payload a waiting call was answered with.
type Replied = (String, Value);

/// A `program/dispatch { reply }` call's wait: what it matches, its slot, and the guest's end of it.
pub(crate) struct GuestWaiter {
    wanted: GuestReply,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    slot: Arc<CallSlot<Replied>>,
    callee: Mutex<Option<Callee<Replied>>>,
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
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Guest(Arc<GuestWaiter>),
    Inbound(Arc<InboundWaiter>),
}

/// A registration in the table; dropping it unregisters the wait, whether it was answered, timed out or its dispatch failed.
pub(super) struct Enrolled {
    entry: Arc<ReplyWaiter>,
    waiters: Arc<Mutex<Vec<Arc<ReplyWaiter>>>>,
}

impl Drop for Enrolled {
    fn drop(&mut self) {
        self.waiters.lock().retain(|w| !Arc::ptr_eq(w, &self.entry));
    }
}

/// One registered guest wait.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub struct ReplyWait {
    waiter: Arc<GuestWaiter>,
    _enrolled: Enrolled,
}

impl ReplyWait {
    /// The reply `(event, payload)`, or why there is none: the wait ran out ([`Down::Timeout`]) or the guest ended.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub fn wait(&self, timeout: std::time::Duration) -> Result<Replied, Down> {
        self.waiter.slot.wait_for(timeout)
    }
}

impl RuntimeKernel {
    fn enroll(&self, entry: ReplyWaiter) -> Enrolled {
        let entry = Arc::new(entry);
        self.reply_waiters.lock().push(Arc::clone(&entry));
        Enrolled { entry, waiters: Arc::clone(&self.reply_waiters) }
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub fn await_reply(&self, wanted: &GuestReply) -> ReplyWait {
        let landing = self.call_landing(|| wanted.events.join("|"));
        let slot = Arc::new(CallSlot::new(String::new(), landing));
        let callee = Callee::new(Arc::clone(&slot), "the guest ended before it replied", "the guest's step panicked before it replied");
        let waiter = Arc::new(GuestWaiter { wanted: wanted.clone(), slot, callee: Mutex::new(Some(callee)) });
        let enrolled = self.enroll(ReplyWaiter::Guest(Arc::clone(&waiter)));
        ReplyWait { waiter, _enrolled: enrolled }
    }

    /// Register the wait for `route`'s answer before its delivery starts, so an answer emitted by the delivery's own
    /// cascade is not missed.
    pub(super) fn await_inbound_reply(&self, route: &InboundRoute, lineage: Arc<super::mount_barrier::MountLineage>) -> (Arc<InboundWaiter>, Enrolled) {
        let slot = Arc::new(CallSlot::new(format!("inbound {}", route.trait_name), self.call_landing(|| route.answer.clone())));
        let callee = Callee::new(Arc::clone(&slot), "the kernel ended before the hook was answered", "the hook's step panicked before it answered");
        let waiter = Arc::new(InboundWaiter { route: route.clone(), lineage, slot, callee: Mutex::new(Some(callee)), failures: Mutex::new(Vec::new()) });
        let enrolled = self.enroll(ReplyWaiter::Inbound(Arc::clone(&waiter)));
        (waiter, enrolled)
    }

    /// A deferred completion of a dispatch failed: every delivery waiting for its answer carries it into its unanswered answer.
    pub fn note_inbound_failure(&self, message: &str) {
        let waiters = self.reply_waiters.lock().clone();
        for waiter in waiters {
            if let ReplyWaiter::Inbound(inbound) = &*waiter {
                inbound.failures.lock().push(message.to_string());
            }
        }
    }

    /// The guest `name` was closed: every call waiting for its reply ends naming it.
    pub(crate) fn end_reply_waits(&self, name: &str) {
        let ended: Vec<Arc<GuestWaiter>> = {
            let mut table = self.reply_waiters.lock();
            let (guests, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *table).into_iter().partition(|w| matches!(**w, ReplyWaiter::Guest(_)));
            *table = rest;
            guests.into_iter().filter_map(|w| match &*w { ReplyWaiter::Guest(guest) => Some(Arc::clone(guest)), ReplyWaiter::Inbound(_) => None }).collect()
        };
        for waiter in ended {
            let callee = waiter.callee.lock().take();
            if let Some(callee) = callee {
                callee.answer(Err(Down::Ended(format!("the guest {name} was closed before it replied"))));
            }
        }
    }

    /// The program was registered again: every call waiting for a reply or an answer ends with `down`.
    pub(crate) fn end_all_reply_waits(&self, down: &Down) {
        let waiters = self.reply_waiters.lock().clone();
        for waiter in waiters {
            match &*waiter {
                ReplyWaiter::Guest(guest) => {
                    let callee = guest.callee.lock().take();
                    if let Some(callee) = callee {
                        callee.answer(Err(down.clone()));
                    }
                }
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
        let waiters = self.reply_waiters.lock().clone();
        if waiters.is_empty() {
            return;
        }
        let mut guests = Vec::new();
        for waiter in &waiters {
            match &**waiter {
                ReplyWaiter::Inbound(inbound) => inbound.offer(outcomes, chain),
                ReplyWaiter::Guest(guest) => guests.push(guest),
            }
        }
        if guests.is_empty() {
            return;
        }
        let response = EventResponse::from_process_results(outcomes, "", "");
        let inputs: std::collections::HashSet<String> = self.external_inputs().into_iter().map(|input| input.event).collect();
        for emitted in &response.emitted_events {
            let Some(payload) = emitted.payload.as_ref() else { continue };
            for waiter in &guests {
                let wanted = &waiter.wanted;
                let named = if wanted.events.is_empty() { !inputs.contains(&emitted.event) } else { wanted.events.iter().any(|e| *e == emitted.event) };
                if !named || payload.get(wanted.field.as_str()) != Some(&wanted.value) {
                    continue;
                }
                let callee = waiter.callee.lock().take();
                if let Some(callee) = callee {
                    let mut seen = Some(payload.clone());
                    if let Some(trait_name) = emitted.source.as_ref().and_then(|source| source.r#trait.as_deref()) {
                        self.redact_sealed_payload(trait_name, &emitted.event, &mut seen);
                    }
                    callee.answer(Ok((emitted.event.clone(), seen.unwrap_or(Value::Null))));
                }
            }
        }
    }
}

/// The reply a call waits for on `waiting`, or why there is none; a wait that runs out names what it waited for. The one
/// wait of `program/dispatch { reply }`, for a guest and for the program's own dispatch alike.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn wait_reply(wanted: &GuestReply, waiting: &ReplyWait) -> Result<(String, Value), String> {
    waiting.wait(std::time::Duration::from_millis(wanted.timeout_ms)).map_err(|down| match down {
        Down::Timeout => {
            let names = if wanted.events.is_empty() { "answer".to_string() } else { wanted.events.join(" or ") };
            let value = match &wanted.value {
                Value::String(text) => text.to_string(),
                other => orbital_core_base::json_value::value_to_json(other).to_string(),
            };
            format!("program/dispatch: no {names} for {} {value} within {} ms", wanted.field, wanted.timeout_ms)
        }
        other => format!("program/dispatch: {other}"),
    })
}

/// `answer` carrying the reply its call waited for, as `reply: { event, payload }`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub fn attach_reply(answer: &mut Value, (event, payload): (String, Value)) {
    if let Value::Object(fields) = answer {
        let mut reply = orbital_core_base::value::ValueMap::default();
        reply.insert("event".into(), Value::string(event));
        reply.insert("payload".into(), payload);
        fields.insert("reply".into(), Value::object(reply));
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
        Some(Value::Array(events)) if !events.is_empty() && events.iter().all(|e| matches!(e, Value::String(s) if !s.is_empty())) => {
            events.iter().filter_map(|e| e.as_str().map(str::to_string)).collect()
        }
        Some(_) => return Err("program/dispatch: reply.events, when given, names the events that answer the call".to_string()),
    };
    let value = match payload.get(field.as_str()) {
        Some(value) if !matches!(value, Value::Null) => value.clone(),
        _ => return Err(format!("program/dispatch: the payload carries no {field} for the reply to match")),
    };
    Ok(GuestReply { events, field, value, timeout_ms })
}
