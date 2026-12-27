//! A client as a host runs it: a [`PortDriver`] whose legs a test's bridge answers on the test's own thread.
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use orbital_core_runtime::client::bridge::{HostTopology, ServerBridge};
use orbital_core_runtime::client::client_kernel::{FailedCause, PortDriver, PortWork};
use orbital_core_runtime::client::{BridgeError, ClientIn, ClientKernel, ClientOut};
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, MountSeed, TransitionRejection};
use orbital_core_runtime::kernel::AwaitingTrait;
use std::sync::Arc;

pub struct Client {
    driver: PortDriver,
    schema: OrbitalSchema,
    /// The I/O the port asked for that no [`Client::answer_all`] did yet.
    held: Mutex<Vec<PortWork>>,
    outs: Mutex<Vec<ClientOut>>,
    now_ms: Mutex<u64>,
}

/// What an input added once every answer it waited on came: its folds, then its last responses.
#[derive(Debug)]
pub struct Settled {
    pub local: Vec<EventResponse>,
    pub added: Vec<EventResponse>,
    pub rejections: Vec<TransitionRejection>,
}

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub message: String,
    pub orbital: Option<String>,
    pub cause: Option<FailedCause>,
}

impl std::ops::Deref for Client {
    type Target = ClientKernel;
    fn deref(&self) -> &ClientKernel {
        self.driver.port().kernel()
    }
}

impl Client {
    pub fn new(schema: OrbitalSchema, bridge: Option<Arc<dyn ServerBridge>>) -> Result<Self, orbital_core_runtime::kernel::EntryError> {
        Self::with_halves(schema, bridge, orbital_core_runtime::config::ProgramHalves::Whole)
    }

    /// [`Self::new`] of a page whose server runs the other half.
    pub fn with_server(schema: OrbitalSchema, bridge: Arc<dyn ServerBridge>) -> Result<Self, orbital_core_runtime::kernel::EntryError> {
        Self::with_halves(schema, Some(bridge), orbital_core_runtime::config::ProgramHalves::Split)
    }

    fn with_halves(schema: OrbitalSchema, bridge: Option<Arc<dyn ServerBridge>>, halves: orbital_core_runtime::config::ProgramHalves) -> Result<Self, orbital_core_runtime::kernel::EntryError> {
        let driver = PortDriver::with_halves(schema.clone(), "test-client", bridge, None, halves, crate::support::SCHEDULER)?;
        Ok(Self { driver, schema, held: Mutex::new(Vec::new()), outs: Mutex::new(Vec::new()), now_ms: Mutex::new(0) })
    }

    fn keep(&self, work: Vec<PortWork>) {
        for item in work {
            match item {
                PortWork::Out(out) => self.outs.lock().push(*out),
                io => self.held.lock().push(io),
            }
        }
    }

    /// Take everything the port has for the host, as a host with several requests open does.
    fn take(&self) {
        let work = self.driver.run(*self.now_ms.lock());
        self.keep(work);
    }

    /// Post `input` and run its local half; what it asks the host for waits for [`Self::answer_all`].
    pub fn post(&self, input: ClientIn) -> u64 {
        let number = self.driver.post(input);
        self.driver.port().run(*self.now_ms.lock());
        number
    }

    /// Answer what the port asked for, one at a time and in order, until it asks for nothing. A refused register is
    /// answered once.
    pub fn answer_all(&self) {
        let mut refused = false;
        loop {
            let mut work = std::mem::take(&mut *self.held.lock());
            if work.is_empty() {
                let next = self.driver.run_to_io(*self.now_ms.lock());
                self.keep(next);
                work = std::mem::take(&mut *self.held.lock());
            }
            if work.is_empty() {
                return;
            }
            for item in work {
                let bridge = self.driver.bridge();
                match item {
                    PortWork::Register if refused => return,
                    PortWork::Register => {
                        let topology = bridge.map_or(Ok(HostTopology::CarriesCircuitState), |bridge| bridge.register(&self.schema));
                        refused = topology.is_err();
                        self.driver.registered(topology);
                    }
                    PortWork::Leg { ask, orbital, leg } => {
                        let answer = bridge.map_or(Err(BridgeError::Network("this host has no server".into())), |bridge| bridge.send_request(&orbital, &leg));
                        self.driver.answer(ask, answer);
                    }
                    PortWork::Out(out) => self.outs.lock().push(*out),
                }
            }
        }
    }

    /// The legs the port asked the host to post that no answer came for yet, each with its orbital.
    pub fn asked(&self) -> Vec<(String, EventRequest)> {
        self.take();
        let held = self.held.lock();
        held.iter().filter_map(|work| if let PortWork::Leg { orbital, leg, .. } = work { Some((orbital.clone(), (**leg).clone())) } else { None }).collect()
    }

    /// What `input` painted before anything was posted.
    pub fn local(&self, input: u64) -> Vec<EventResponse> {
        self.take();
        self.outs
            .lock()
            .iter()
            .flat_map(|out| match out {
                ClientOut::Local { input: of, responses, .. } if *of == input => responses.clone(),
                ClientOut::Mounted { input: of, seeds, .. } if *of == input => seeds.iter().map(|seed| seed.response.clone()).collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// The traits `input` named as awaiting its legs, before and after the host declared its topology.
    pub fn awaited(&self, input: u64) -> Vec<AwaitingTrait> {
        self.take();
        self.outs
            .lock()
            .iter()
            .flat_map(|out| match out {
                ClientOut::Local { input: of, awaiting, .. } | ClientOut::Mounted { input: of, awaiting, .. } | ClientOut::Awaiting { input: of, awaiting }
                    if *of == input =>
                {
                    awaiting.clone()
                }
                _ => Vec::new(),
            })
            .collect()
    }

    /// Whether `input` is done or failed.
    pub fn is_settled(&self, input: u64) -> bool {
        self.take();
        self.outs.lock().iter().any(|out| matches!(out, ClientOut::Done { input: of, .. } | ClientOut::Failed { input: of, .. } if *of == input))
    }

    /// Answer everything asked for and read how `input` ended.
    pub fn settle(&self, input: u64) -> Result<Settled, Failure> {
        self.answer_all();
        let local = self.local(input);
        let mut added = Vec::new();
        for out in self.outs.lock().iter() {
            match out {
                ClientOut::Folded { input: of, response } if *of == input => added.push((**response).clone()),
                ClientOut::Done { input: of, responses, rejections, .. } if *of == input => {
                    added.extend(responses.iter().cloned());
                    return Ok(Settled { local, added, rejections: rejections.clone() });
                }
                ClientOut::Failed { input: of, message, orbital, cause, .. } if *of == input => {
                    return Err(Failure { message: message.clone(), orbital: orbital.clone(), cause: cause.clone() });
                }
                _ => {}
            }
        }
        panic!("input {input} neither finished nor failed: {:?}", self.outs.lock());
    }

    pub fn begin(&self, trait_name: &str, event: &str, payload: Value) -> u64 {
        self.post(ClientIn::Dispatch { trait_name: trait_name.into(), entity_id: None, event: event.into(), payload: Some(payload) })
    }

    pub fn dispatch(&self, trait_name: &str, event: &str, payload: Value) -> Result<Settled, Failure> {
        self.settle(self.begin(trait_name, event, payload))
    }

    pub fn begin_mount(&self, route: Option<&str>, seeds: &[MountSeed], payload: Value) -> u64 {
        self.post(ClientIn::Mount { route: route.map(Into::into), crumb: None, seeds: seeds.to_vec(), payload: Some(payload) })
    }

    pub fn mount(&self, route: Option<&str>, seeds: &[MountSeed], payload: Value) -> Result<Settled, Failure> {
        self.settle(self.begin_mount(route, seeds, payload))
    }

    /// Move the host's clock to `now_ms` and run what is due then, as the port's wake does.
    pub fn begin_wake(&self, now_ms: u64) -> u64 {
        *self.now_ms.lock() = now_ms;
        self.post(ClientIn::Wake { picture: true })
    }

    pub fn wake(&self, now_ms: u64) -> Result<Settled, Failure> {
        self.settle(self.begin_wake(now_ms))
    }

    /// One frame of the live stream: `{ "type": "dispatch", orbitalName, request, response }` or
    /// `{ "type": "bus", event, payload, source, target }`.
    pub fn frame(&self, data: &serde_json::Value) -> Result<Settled, Failure> {
        self.settle(self.post(ClientIn::FeedFrame { id: None, data: data.to_string() }))
    }
}
