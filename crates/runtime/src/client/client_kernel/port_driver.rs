//! A typed host's side of a [`ClientPort`] (P-058 W19b-5): a native host whose bridge registers the program and sends
//! legs itself, and whose lazy programs are read where they stand. The port decides every page, mount and history step;
//! the driver only does the host's I/O, so the host paints what the port answers and keeps no navigation of its own.

use std::sync::Arc;

use orbital_core_base::schema::types::OrbitalSchema;

use std::prelude::v1::*;

use super::{ClientIn, ClientOut, ClientPort, LazyAnswer, LegAnswer};
use crate::client::bridge::{HostTopology, ServerBridge};
use crate::client::http::BridgeError;
use crate::effects::response::{EventRequest, EventResponse};

/// What a run hands its host to do: the I/O that blocks, and what it paints.
#[derive(Debug)]
pub enum PortWork {
    /// Register the program with the bridge, off the thread that paints, then answer with [`PortDriver::registered`].
    Register,
    /// Send `leg` to `orbital` on the bridge, off the thread that paints, then answer with [`PortDriver::answer`].
    Leg { ask: u64, orbital: String, leg: EventRequest },
    /// Every other out, in order: pages, mounts, folds, trails, failures, the next wake.
    Out(ClientOut),
}

pub struct PortDriver {
    port: ClientPort,
    bridge: Option<Arc<dyn ServerBridge>>,
    schema: OrbitalSchema,
}

impl PortDriver {
    /// A port over `schema` posting through `bridge` (none: a host with no server, whose legs are dropped), reading lazy
    /// programs through `lazy` (none: the program's lazy pages cannot open on this host, and say so).
    pub fn new(
        schema: OrbitalSchema,
        client_id: impl Into<String>,
        bridge: Option<Arc<dyn ServerBridge>>,
        lazy: Option<Arc<dyn crate::LazySource>>,
    ) -> Result<Self, crate::kernel::EntryError> {
        Ok(Self { port: ClientPort::reading_lazy(schema.clone(), client_id, lazy)?, bridge, schema })
    }

    pub fn port(&self) -> &ClientPort {
        &self.port
    }

    pub fn bridge(&self) -> Option<Arc<dyn ServerBridge>> {
        self.bridge.clone()
    }

    pub fn post(&self, input: ClientIn) -> u64 {
        self.port.post(input)
    }

    /// The bridge's answer to [`PortWork::Register`].
    pub fn registered(&self, topology: Result<HostTopology, BridgeError>) {
        self.port.post_registered(topology);
    }

    /// The bridge's answer to [`PortWork::Leg`] `ask`.
    pub fn answer(&self, ask: u64, response: Result<EventResponse, BridgeError>) {
        self.port.post_read_answer(ask, response);
    }

    /// Register on `bridge`, as a host thread does for [`PortWork::Register`].
    pub fn register_on(bridge: &dyn ServerBridge, schema: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        bridge.register(schema)
    }

    pub fn schema(&self) -> &OrbitalSchema {
        &self.schema
    }

    /// Run what was posted at monotonic `now_ms` and hand back the host's work. A host with no bridge is answered here:
    /// its register says there is no host, and a lazy file it cannot read fails the navigation by name.
    pub fn run(&self, now_ms: u64) -> Vec<PortWork> {
        let mut work = Vec::new();
        loop {
            self.port.run(now_ms);
            let mut answered = false;
            while let Some(out) = self.port.take() {
                match out {
                    ClientOut::Register if self.bridge.is_none() => {
                        answered = true;
                        self.port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
                    }
                    ClientOut::Register => work.push(PortWork::Register),
                    ClientOut::ReadLazy { ask, file } => {
                        answered = true;
                        let message = format!("this host reads no lazy programs, so {file} cannot open");
                        self.port.post(ClientIn::LazyRead { ask, answer: LazyAnswer::Unreadable { message } });
                    }
                    ClientOut::Post { ask, orbital, leg } => work.push(PortWork::Leg { ask, orbital, leg }),
                    other => work.push(PortWork::Out(other)),
                }
            }
            if !answered {
                return work;
            }
        }
    }

    /// [`Self::run`] doing the I/O on the calling thread until nothing waits on the bridge: a host with no thread that
    /// paints (a terminal, a probe, a test). Answers every out in order.
    pub fn run_blocking(&self, now_ms: u64) -> Vec<ClientOut> {
        let mut outs = Vec::new();
        loop {
            let mut waited = false;
            for item in self.run(now_ms) {
                match item {
                    PortWork::Register => {
                        waited = true;
                        let topology = match &self.bridge {
                            Some(bridge) => bridge.register(&self.schema),
                            None => Ok(HostTopology::CarriesCircuitState),
                        };
                        self.registered(topology);
                    }
                    PortWork::Leg { ask, orbital, leg } => {
                        waited = true;
                        let response = match &self.bridge {
                            Some(bridge) => bridge.send_request(&orbital, &leg),
                            None => Err(BridgeError::Network("this host has no server".to_string())),
                        };
                        self.answer(ask, response);
                    }
                    PortWork::Out(out) => outs.push(out),
                }
            }
            if !waited {
                return outs;
            }
        }
    }
}
