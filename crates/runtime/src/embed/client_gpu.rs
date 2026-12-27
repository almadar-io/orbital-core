//! The `gpu/` asks a client-role kernel holds for a host that installed a GPU answerer in it (EXEC-GPU-1). A client
//! dispatch never awaits its host, so every `gpu/` ask is answered `ServiceDeferred` and kept here in ask order; the
//! kernel says which may start ([`ClientGpu::take_ask`]) and in what order their answers go out
//! ([`ClientGpu::completions`]); each outcome comes back as its route event, dispatched with the payload held here, so
//! no handle or byte crosses to the host.

use std::prelude::v1::*;

use super::server::{held_completion, HeldGpuAsk, HeldGpuCompletion};
use super::wire::CallSiteWire;
use crate::kernel::RuntimeKernel;
use crate::resumable::{CallSite, DirectOs, IoAnswer, IoRequest};
use orbital_core_base::os::{family_of, OsError, OsErrorKind, OsFamily, OsOp};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Default)]
struct Held {
    on: bool,
    asks: VecDeque<HeldGpuAsk>,
    /// The asks the host has started, oldest first, each with its outcome once it has one.
    under_way: VecDeque<UnderWay>,
    /// The buffers made with the `map-read` usage: the device refuses work on one while it is mapped.
    map_read: HashSet<i64>,
    payloads: HashMap<u64, Value>,
    next: u64,
}

#[derive(Debug)]
struct UnderWay {
    ask: HeldGpuAsk,
    outcome: Option<Result<Value, OsError>>,
}

impl Held {
    /// A job handed to the device's queue leaves room for the next one: the queue runs jobs in the order they come
    /// (EXEC-GPU-5). Every other ask makes or ends something a job may use, so it runs alone.
    fn overlaps(&self, ask: &HeldGpuAsk) -> bool {
        ask.op == OsOp::GpuSubmit && !(ask.args.get(1).and_then(Value::as_list)).is_some_and(|commands| {
            commands.iter().any(|command| {
                let read = command.as_object().and_then(|c| c.get("read")).and_then(|r| r.get("buffer")).and_then(|b| b.as_int());
                read.is_some_and(|buffer| self.map_read.contains(&buffer))
            })
        })
    }

    fn note_made(&mut self, ask: &HeldGpuAsk, outcome: &Result<Value, OsError>) {
        let (OsOp::GpuBufferCreate, Ok(made)) = (ask.op, outcome) else { return };
        let mapped = ask.args.get(1).and_then(|desc| desc.get("usage")).and_then(|usage| {
            usage.as_list().map(|names| names.iter().any(|name| name.as_str() == Some("map-read")))
        });
        if let (Some(true), Some(buffer)) = (mapped, made.get("buffer").and_then(|b| b.as_int())) {
            self.map_read.insert(buffer);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ClientGpu {
    held: Mutex<Held>,
}

impl ClientGpu {
    pub(crate) fn hold(&self) {
        self.held.lock().on = true;
    }

    pub(crate) fn take_ask(&self) -> Option<HeldGpuAsk> {
        let mut held = self.held.lock();
        let next = held.asks.front()?;
        let free = held.under_way.is_empty()
            || (held.overlaps(next) && held.under_way.iter().all(|other| held.overlaps(&other.ask)));
        if !free {
            return None;
        }
        let ask = held.asks.pop_front()?;
        held.under_way.push_back(UnderWay { ask: ask.clone(), outcome: None });
        Some(ask)
    }

    /// The host's `outcome` for the ask it took as `ask.ticket`, and the completions that may go out now: an answer
    /// waits for those of the asks before it.
    pub(crate) fn completions(
        &self,
        kernel: &RuntimeKernel,
        ask: &HeldGpuAsk,
        outcome: Result<Value, OsError>,
    ) -> Vec<HeldGpuCompletion> {
        let settled = {
            let mut held = self.held.lock();
            held.note_made(ask, &outcome);
            if let Some(started) = held.under_way.iter_mut().find(|started| started.ask.ticket == ask.ticket) {
                started.outcome.get_or_insert(outcome);
            }
            let mut settled = Vec::new();
            while held.under_way.front().is_some_and(|first| first.outcome.is_some()) {
                settled.extend(held.under_way.pop_front().and_then(|first| Some((first.ask, first.outcome?))));
            }
            settled
        };
        settled
            .into_iter()
            .filter_map(|(ask, outcome)| {
                held_completion(kernel, &ask, outcome, |payload| {
                    let mut held = self.held.lock();
                    held.next += 1;
                    let ticket = held.next;
                    held.payloads.insert(ticket, payload);
                    ticket
                })
            })
            .collect()
    }

    pub(crate) fn take_payload(&self, ticket: u64) -> Option<Value> {
        self.held.lock().payloads.remove(&ticket)
    }
}

impl DirectOs for ClientGpu {
    fn ask(&self, request: IoRequest, site: Option<CallSite>) -> Option<IoAnswer> {
        let IoRequest::Os {
            op,
            args,
            key,
            orbital,
            ..
        } = request
        else {
            return None;
        };
        if family_of(op) != OsFamily::Gpu {
            return None;
        }
        let mut held = self.held.lock();
        if !held.on {
            return None;
        }
        let routed = site
            .as_ref()
            .is_some_and(|site| site.emit.success.is_some() || site.emit.failure.is_some());
        if key.is_none() || !routed {
            return Some(IoAnswer::Os(Err(OsError::new(
                OsErrorKind::Unsupported,
                "a client answers a gpu call later, so the call needs a key and an emit route"
                    .to_string(),
            ))));
        }
        held.next += 1;
        let ticket = held.next;
        held.asks.push_back(HeldGpuAsk {
            ticket,
            op,
            args,
            key,
            site: site.as_ref().map(CallSiteWire::from),
            orbital,
        });
        Some(IoAnswer::ServiceDeferred)
    }
}
