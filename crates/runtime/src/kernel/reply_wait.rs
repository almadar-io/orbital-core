//! `program/dispatch { reply }` (EXEC-CONC-7, EXEC-AGENT-1): a keyed call waiting for an outcome the program it dispatched
//! into reaches later, in any of its dispatches, is answered by the first emit whose payload carries the same match value:
//! one of `events`, or with none named, any emit that is not itself a declared input (the call's answers, never a request
//! the module forwards with the same key).

use super::RuntimeKernel;
use crate::effects::response::EventResponse;
use crate::process_result::ProcessEventResult;
pub use crate::resumable::GuestReply;
use orbital_core_base::sync::{Condvar, Mutex};
use orbital_core_base::value::Value;
use std::sync::Arc;

pub struct ReplyWaiter {
    wanted: GuestReply,
    got: Mutex<Option<(String, Value)>>,
    ready: Condvar,
}

/// One registered wait; dropping it unregisters it, whether it was answered, timed out or its dispatch failed.
pub struct ReplyWait {
    waiter: Arc<ReplyWaiter>,
    waiters: Arc<Mutex<Vec<Arc<ReplyWaiter>>>>,
}

impl ReplyWait {
    /// The reply `(event, payload)`, or `None` when none came within `timeout`.
    pub fn wait(&self, timeout: std::time::Duration) -> Option<(String, Value)> {
        let deadline = std::time::Instant::now() + timeout;
        let mut got = self.waiter.got.lock();
        while got.is_none() {
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            self.waiter.ready.wait_for(&mut got, deadline - now);
        }
        got.clone()
    }
}

impl Drop for ReplyWait {
    fn drop(&mut self) {
        self.waiters.lock().retain(|w| !Arc::ptr_eq(w, &self.waiter));
    }
}

impl RuntimeKernel {
    pub fn await_reply(&self, wanted: &GuestReply) -> ReplyWait {
        let waiter = Arc::new(ReplyWaiter { wanted: wanted.clone(), got: Mutex::new(None), ready: Condvar::new() });
        self.reply_waiters.lock().push(Arc::clone(&waiter));
        tracing::debug!(target: "almadar:runtime:reply-wait", kernel = ?(self as *const Self), waiters = ?Arc::as_ptr(&self.reply_waiters), field = %wanted.field, value = ?wanted.value, "reply:await");
        ReplyWait { waiter, waiters: Arc::clone(&self.reply_waiters) }
    }

    /// Offer what a finished dispatch emitted to the waiting calls; a sealed field reaches the caller as its stub.
    pub(super) fn offer_replies(&self, outcomes: &[(String, ProcessEventResult)]) {
        if tracing::enabled!(target: "almadar:runtime:reply-wait", tracing::Level::DEBUG) {
            let response = EventResponse::from_process_results(outcomes, "", "");
            let keyed: Vec<_> = response.emitted_events.iter().filter_map(|e| e.payload.as_ref().and_then(|p| p.get("key")).map(|k| (e.event.clone(), k.clone()))).collect();
            if !keyed.is_empty() {
                tracing::debug!(target: "almadar:runtime:reply-wait", kernel = ?(self as *const Self), waiters = ?Arc::as_ptr(&self.reply_waiters), count = self.reply_waiters.lock().len(), emitted = ?keyed, "reply:offer");
            }
        }
        if self.reply_waiters.lock().is_empty() {
            return;
        }
        let response = EventResponse::from_process_results(outcomes, "", "");
        let inputs: std::collections::HashSet<String> = self.external_inputs().into_iter().map(|input| input.event).collect();
        for emitted in &response.emitted_events {
            let Some(payload) = emitted.payload.as_ref() else { continue };
            let waiters = self.reply_waiters.lock().clone();
            for waiter in waiters {
                let wanted = &waiter.wanted;
                let named = if wanted.events.is_empty() { !inputs.contains(&emitted.event) } else { wanted.events.iter().any(|e| *e == emitted.event) };
                if !named || payload.get(wanted.field.as_str()) != Some(&wanted.value) {
                    continue;
                }
                let mut got = waiter.got.lock();
                if got.is_none() {
                    let mut seen = Some(payload.clone());
                    if let Some(trait_name) = emitted.source.as_ref().and_then(|source| source.r#trait.as_deref()) {
                        self.redact_sealed_payload(trait_name, &emitted.event, &mut seen);
                    }
                    *got = Some((emitted.event.clone(), seen.unwrap_or(Value::Null)));
                    waiter.ready.notify_all();
                }
            }
        }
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
        Some(Value::Array(events)) if !events.is_empty() => events.iter().filter_map(|e| e.as_str().map(str::to_string)).collect(),
        Some(_) => return Err("program/dispatch: reply.events, when given, names the events that answer the call".to_string()),
    };
    let value = match payload.get(field.as_str()) {
        Some(value) if !matches!(value, Value::Null) => value.clone(),
        _ => return Err(format!("program/dispatch: the payload carries no {field} for the reply to match")),
    };
    Ok(GuestReply { events, field, value, timeout_ms })
}
