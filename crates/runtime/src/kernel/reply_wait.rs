//! `program/dispatch { reply }` into a guest (EXEC-CONC-7): a call waiting for an outcome the guest reaches later, in any of
//! its dispatches, is answered by the first emit of one of its events whose payload carries the same match value.

use super::call::{CallSlot, Callee, Down};
use super::RuntimeKernel;
use crate::effects::response::EventResponse;
use crate::process_result::ProcessEventResult;
use crate::resumable::GuestReply;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// The event and payload a waiting call was answered with.
type Replied = (String, Value);

/// What a waiting call matches, its slot, and the guest's end of it: held in the guest kernel's table, so the guest
/// ending (closed, its kernel dropped) ends the call.
pub(crate) struct ReplyWaiter {
    wanted: GuestReply,
    slot: Arc<CallSlot<Replied>>,
    callee: Mutex<Option<Callee<Replied>>>,
}

/// One registered wait; dropping it unregisters it, whether it was answered, timed out or its dispatch failed.
pub(crate) struct ReplyWait {
    waiter: Arc<ReplyWaiter>,
    waiters: Arc<Mutex<Vec<Arc<ReplyWaiter>>>>,
}

impl ReplyWait {
    /// The reply `(event, payload)`, or why there is none: the wait ran out ([`Down::Timeout`]) or the guest ended.
    pub(crate) fn wait(&self, timeout: std::time::Duration) -> Result<Replied, Down> {
        self.waiter.slot.wait_for(timeout)
    }
}

impl Drop for ReplyWait {
    fn drop(&mut self) {
        self.waiters.lock().retain(|w| !Arc::ptr_eq(w, &self.waiter));
    }
}

impl RuntimeKernel {
    pub(crate) fn await_reply(&self, wanted: &GuestReply) -> ReplyWait {
        let landing = self.call_landing(|| wanted.events.join("|"));
        let slot = Arc::new(CallSlot::new(String::new(), landing));
        let callee = Callee::new(Arc::clone(&slot), "the guest ended before it replied", "crashed: the guest's step panicked before it replied");
        let waiter = Arc::new(ReplyWaiter { wanted: wanted.clone(), slot, callee: Mutex::new(Some(callee)) });
        self.reply_waiters.lock().push(Arc::clone(&waiter));
        ReplyWait { waiter, waiters: Arc::clone(&self.reply_waiters) }
    }

    /// The guest `name` was closed: every call waiting for its reply ends naming it.
    pub(crate) fn end_reply_waits(&self, name: &str) {
        let waiters = std::mem::take(&mut *self.reply_waiters.lock());
        for waiter in waiters {
            let callee = waiter.callee.lock().take();
            if let Some(callee) = callee {
                callee.answer(Err(Down::Ended(format!("the guest {name} was closed before it replied"))));
            }
        }
    }

    /// Offer what a finished dispatch emitted to the waiting calls; a sealed field reaches the caller as its stub.
    pub(super) fn offer_replies(&self, outcomes: &[(String, ProcessEventResult)]) {
        if self.reply_waiters.lock().is_empty() {
            return;
        }
        let response = EventResponse::from_process_results(outcomes, "", "");
        for emitted in &response.emitted_events {
            let Some(payload) = emitted.payload.as_ref() else { continue };
            let waiters = self.reply_waiters.lock().clone();
            for waiter in waiters {
                let wanted = &waiter.wanted;
                if !wanted.events.iter().any(|e| *e == emitted.event) || payload.get(wanted.field.as_str()) != Some(&wanted.value) {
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
