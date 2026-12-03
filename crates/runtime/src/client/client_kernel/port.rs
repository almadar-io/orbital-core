//! The client port (P-058 step 11 W12): a host drives a client kernel with messages instead of a blocking bridge.
//! [`ClientPort::post`] only enqueues; [`ClientPort::run`] drains on the calling thread until every job waits on an
//! answer; [`ClientPort::take`] hands out what the host must do: register the program, post a leg raw, paint, or wake
//! the kernel later. The jobs, their order, the session revival and the rollbacks are the kernel's, the same ones a
//! blocking caller runs, so a host keeps no mount record, retry loop, call lock or tick timer.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::jobs::{Advance, Job};
use super::{ClientKernel, Flight};
use crate::client::http::BridgeError;
use crate::client::refusal::{answer_of_leg, topology_of_register};
use crate::effects::response::{EventRequest, EventResponse, MountSeed};
use crate::kernel::AwaitingTrait;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A host's answer to one request the port asked it to make.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LegAnswer {
    /// The host answered with an HTTP `status` and `body`; the kernel reads it.
    Answered { status: u16, body: String },
    /// No answer came: the network failed.
    Unreachable { message: String },
}

/// What a host posts into the port.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ClientIn {
    /// The host's answer to [`ClientOut::Register`]; work posted before it waits.
    Registered { answer: LegAnswer },
    /// An event for a trait of this client's program.
    Dispatch {
        #[serde(rename = "trait")]
        trait_name: String,
        #[serde(rename = "entityId")]
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        entity_id: Option<String>,
        event: String,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        payload: Option<Value>,
    },
    /// A page's mount: each seed's lifecycle event, then one mount leg per owning orbital.
    Mount {
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        route: Option<String>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
        crumb: Option<String>,
        seeds: Vec<MountSeed>,
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "EventPayload", optional))]
        payload: Option<Value>,
    },
    /// The answer to [`ClientOut::Post`] `ask`.
    Answer { ask: u64, answer: LegAnswer },
    /// The instant the kernel named in [`ClientOut::NextWake`] came: its due ticks run.
    Wake,
}

/// What the port hands a host.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ClientOut {
    /// Tell the host the program this client runs, and post its answer as [`ClientIn::Registered`].
    Register {
        #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonObject"))]
        program: Box<OrbitalSchema>,
    },
    /// Post `leg` to `orbital` raw, and post its answer as [`ClientIn::Answer`] `ask`.
    Post { ask: u64, orbital: String, leg: EventRequest },
    /// What input `input` painted before anything was posted, and the traits now awaiting its legs.
    Local { input: u64, responses: Vec<EventResponse>, awaiting: Vec<AwaitingTrait> },
    /// Input `input`'s legs are settled: what each answer added, in order.
    Done { input: u64, responses: Vec<EventResponse> },
    /// Input `input` failed.
    Failed { input: u64, message: String },
    /// How many milliseconds after the last [`ClientPort::run`]'s instant to post [`ClientIn::Wake`]; `None` while
    /// nothing is ever due.
    NextWake {
        #[serde(rename = "inMs")]
        in_ms: Option<u64>,
    },
}

/// A job waiting for the answer to its post.
struct Parked {
    input: u64,
    number: Option<u64>,
    job: Job,
}

#[derive(Default)]
struct PortState {
    inbox: VecDeque<(u64, ClientIn)>,
    outbox: VecDeque<ClientOut>,
    next_input: u64,
    next_ask: u64,
    registered: bool,
    asked: bool,
    parked: HashMap<u64, Parked>,
    /// The input each ordered job settles, by its place in the order.
    ordered: HashMap<u64, u64>,
    /// The instant last named in [`ClientOut::NextWake`], on the host's monotonic clock.
    wake: Option<Option<u64>>,
}

pub struct ClientPort {
    kernel: ClientKernel,
    state: Mutex<PortState>,
    draining: AtomicBool,
}

impl ClientPort {
    /// A port over a fresh client kernel for `schema`, whose session the host names `client_id`.
    pub fn new(schema: OrbitalSchema, client_id: impl Into<String>) -> Result<Self, crate::kernel::EntryError> {
        Ok(Self { kernel: ClientKernel::ported(schema, client_id.into())?, state: Mutex::new(PortState::default()), draining: AtomicBool::new(false) })
    }

    /// The kernel behind the port, for the direct reads (state, circuits, theme).
    pub fn kernel(&self) -> &ClientKernel {
        &self.kernel
    }

    /// Enqueue `input`; nothing runs until [`Self::run`]. Answers the input's number, which every out it causes carries.
    pub fn post(&self, input: ClientIn) -> u64 {
        let mut state = self.state.lock();
        let number = state.next_input;
        state.next_input += 1;
        state.inbox.push_back((number, input));
        number
    }

    /// Drain what was posted on the calling thread, at monotonic `now_ms`, until every job waits on an answer. A run
    /// that finds another thread draining returns at once; that thread drains this run's inputs too.
    pub fn run(&self, now_ms: u64) {
        loop {
            if self.draining.swap(true, Ordering::AcqRel) {
                return;
            }
            while let Some((input, message)) = self.next_input() {
                self.handle(input, message, now_ms);
                self.pump();
            }
            self.pump();
            self.name_next_wake(now_ms);
            self.draining.store(false, Ordering::Release);
            if !self.has_runnable_input() {
                return;
            }
        }
    }

    /// The next thing the host must do, in order.
    pub fn take(&self) -> Option<ClientOut> {
        self.state.lock().outbox.pop_front()
    }

    fn out(&self, out: ClientOut) {
        self.state.lock().outbox.push_back(out);
    }

    /// The next input to handle: in order once the host answered the register; before, only that answer (asking for
    /// it once).
    fn next_input(&self) -> Option<(u64, ClientIn)> {
        let mut state = self.state.lock();
        if state.registered {
            return state.inbox.pop_front();
        }
        if let Some(at) = state.inbox.iter().position(|(_, input)| matches!(input, ClientIn::Registered { .. })) {
            return state.inbox.remove(at);
        }
        if !state.asked {
            state.asked = true;
            if let Some(program) = self.kernel.program.clone() {
                state.outbox.push_back(ClientOut::Register { program: Box::new(program) });
            }
        }
        None
    }

    fn has_runnable_input(&self) -> bool {
        let state = self.state.lock();
        if state.registered {
            !state.inbox.is_empty()
        } else {
            state.inbox.iter().any(|(_, input)| matches!(input, ClientIn::Registered { .. }))
        }
    }

    fn handle(&self, input: u64, message: ClientIn, now_ms: u64) {
        match message {
            ClientIn::Registered { answer } => {
                let declared = match answer {
                    LegAnswer::Answered { status, body } => topology_of_register(status, &body),
                    LegAnswer::Unreachable { message } => Err(BridgeError::Network(message)),
                };
                match declared {
                    Ok(topology) => {
                        self.kernel.registered(topology);
                        self.state.lock().registered = true;
                    }
                    Err(e) => {
                        self.state.lock().asked = false;
                        self.out(ClientOut::Failed { input, message: e.to_string() });
                    }
                }
            }
            ClientIn::Dispatch { trait_name, entity_id, event, payload } => {
                match self.kernel.begin(&trait_name, entity_id.as_deref(), &event, payload.unwrap_or(Value::Null)) {
                    Ok(begun) => {
                        self.out(ClientOut::Local { input, responses: vec![begun.local.clone()], awaiting: begun.awaiting().to_vec() });
                        let added = EventResponse { success: true, ..Default::default() };
                        self.enqueue(input, begun.flight.as_ref(), ClientKernel::dispatch_job(&begun, added));
                    }
                    Err(e) => self.out(ClientOut::Failed { input, message: e.to_string() }),
                }
            }
            ClientIn::Mount { route, crumb, seeds, payload } => {
                match self.kernel.begin_route_mount_crumbed(route.as_deref(), crumb.as_deref(), &seeds, payload.unwrap_or(Value::Null)) {
                    Ok(begun) => {
                        let responses = begun.locals().map(|(_, local)| local.clone()).collect();
                        self.out(ClientOut::Local { input, responses, awaiting: begun.awaiting().cloned().collect() });
                        self.enqueue(input, begun.flight.as_ref(), ClientKernel::mount_job(&begun));
                    }
                    Err(e) => self.out(ClientOut::Failed { input, message: e.to_string() }),
                }
            }
            ClientIn::Wake => match self.kernel.begin_frame(now_ms) {
                Ok(Some(begun)) => {
                    self.out(ClientOut::Local { input, responses: begun.local().to_vec(), awaiting: begun.awaiting() });
                    self.enqueue(input, begun.flight.as_ref(), ClientKernel::frame_job(&begun, false));
                }
                Ok(None) => self.out(ClientOut::Done { input, responses: Vec::new() }),
                Err(e) => self.out(ClientOut::Failed { input, message: e.to_string() }),
            },
            ClientIn::Answer { ask, answer } => {
                let Some(parked) = self.state.lock().parked.remove(&ask) else {
                    self.out(ClientOut::Failed { input, message: format!("an answer came for ask {ask}, which nothing is waiting on") });
                    return;
                };
                let answer = match answer {
                    LegAnswer::Answered { status, body } => answer_of_leg(status, &body),
                    LegAnswer::Unreachable { message } => Err(BridgeError::Network(message)),
                };
                let Parked { input: owner, number, mut job } = parked;
                let advance = job.answered(&self.kernel, answer);
                self.stepped(owner, number, job, advance);
            }
        }
    }

    /// Put `input`'s job in its flight's place, or run it now when it waits for no flight.
    fn enqueue(&self, input: u64, flight: Option<&Arc<Flight>>, mut job: Job) {
        match flight {
            Some(flight) => {
                if let Err(e) = self.kernel.flights.fill(flight, job) {
                    self.out(ClientOut::Failed { input, message: e.to_string() });
                    return;
                }
                self.state.lock().ordered.insert(flight.number, input);
            }
            None => {
                let advance = job.advance(&self.kernel);
                self.stepped(input, None, job, advance);
            }
        }
    }

    /// Run the front job while it is ready, each to its first post or its end.
    fn pump(&self) {
        while let Some((number, mut job)) = self.kernel.flights.take_front() {
            let Some(input) = self.state.lock().ordered.remove(&number) else {
                tracing::error!(target: orbital_core_base::logging::ns::BRIDGE, number, "a flight no input of this port filled was run");
                self.kernel.flights.finish(number);
                continue;
            };
            let advance = job.advance(&self.kernel);
            self.stepped(input, Some(number), job, advance);
        }
    }

    fn stepped(&self, input: u64, number: Option<u64>, job: Job, advance: Advance) {
        match advance {
            Advance::Post { orbital, leg } => {
                let mut state = self.state.lock();
                let ask = state.next_ask;
                state.next_ask += 1;
                state.parked.insert(ask, Parked { input, number, job });
                state.outbox.push_back(ClientOut::Post { ask, orbital, leg });
            }
            Advance::Done(done) => {
                if let Some(number) = number {
                    self.kernel.flights.finish(number);
                }
                self.out(match done {
                    Ok(responses) => ClientOut::Done { input, responses },
                    Err(e) => ClientOut::Failed { input, message: e.to_string() },
                });
            }
        }
    }

    /// Tell the host when to wake the kernel next, when that instant changed.
    fn name_next_wake(&self, now_ms: u64) {
        let in_ms = self.kernel.embedded.next_wake_in_ms(now_ms);
        let at = in_ms.map(|wait| now_ms.saturating_add(wait));
        let mut state = self.state.lock();
        if state.wake != Some(at) {
            state.wake = Some(at);
            state.outbox.push_back(ClientOut::NextWake { in_ms });
        }
    }
}
