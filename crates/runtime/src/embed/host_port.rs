//! The one host port (P-058 step 11 W8): everything a host does with a served kernel is post a message in and take what
//! comes out. A host posts a request, the answers to an ask, a wake at the instant the kernel named, or a stream opened or
//! closed; it takes asks to answer with raw I/O, replies, and the next instant to wake the kernel. Queued work, tick
//! firing and the order replies come out in are the kernel's, so a host neither sequences nor retries anything.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::server::{EmbeddedServer, ServerProgress, ServerRefusal};
use crate::effects::response::{EventRequest, EventResponse};
use crate::effects::LiveBroadcastItem;
use crate::kernel::request::RequestCaller;
use crate::resumable::{CallSite, IoReply, PendingRequest};
use orbital_core_base::os::OsError;
use orbital_core_base::protocols::ProtocolSide;
use orbital_core_base::value::Value;
use std::collections::{HashMap, VecDeque};

/// A message a host posts to the kernel.
pub enum PortIn {
    Request { orbital: String, request: Box<EventRequest>, caller: RequestCaller },
    /// The host started on `side` (EXEC-ENDPOINT-3): the kernel runs its boot mounts on the frame `entity_id`.
    Boot { side: ProtocolSide, entity_id: Option<String> },
    Answer { flight: u64, replies: Vec<IoReply> },
    /// A keyed ask the host answered deferred has its outcome (EXEC-QUEUE-10): the kernel starts the event its call
    /// site's route fires.
    Completion { site: CallSite, key: String, outcome: Result<Value, OsError> },
    /// The instant the last [`PortOut::NextWake`] named has come.
    Wake,
    StreamOpened { client: String },
    StreamClosed { stream: u64 },
}

/// What a reply answers: a request the host posted, or a tick the kernel fired on a wake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Request,
    Tick { orbital: String, trait_name: String, tick: String },
    /// A boot mount batch of `orbital`.
    Boot { orbital: String },
    /// The completion of the keyed ask `key`.
    Completion { key: String },
}

/// What the kernel hands its host.
#[derive(Debug)]
pub enum PortOut {
    /// Raw I/O to answer with [`PortIn::Answer`] under `flight`.
    Asks { ticket: u64, flight: u64, requests: Vec<PendingRequest> },
    Reply { ticket: u64, origin: Origin, result: Result<EventResponse, ServerRefusal> },
    /// Live items, in order: the host relays each through the kernel's release, as with a wake's `relayed`.
    Relayed { items: Vec<LiveBroadcastItem> },
    /// How long after the post's `now_ms` to post [`PortIn::Wake`]; `None`: no wake until the host posts again.
    NextWake { in_ms: Option<u64> },
}

#[derive(Default)]
struct Tickets {
    next: u64,
    by_flight: HashMap<u64, (u64, Origin)>,
    by_queued: HashMap<u64, (u64, Origin)>,
    out: VecDeque<PortOut>,
}

impl Tickets {
    fn mint(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
}

pub struct HostPort {
    server: EmbeddedServer,
    tickets: Tickets,
}

impl HostPort {
    pub fn new(server: EmbeddedServer) -> Self {
        Self { server, tickets: Tickets::default() }
    }

    pub fn server(&self) -> &EmbeddedServer {
        &self.server
    }

    /// Post `input` at monotonic `now_ms`. Answers the ticket the input is known by: a request's own (an answer carries
    /// on its request's), a wake's pass, a stream's id.
    // `&mut`: a second poster could drain a queued answer before its ticket is recorded.
    pub fn post(&mut self, input: PortIn, now_ms: u64) -> u64 {
        let ticket = match input {
            PortIn::Request { orbital, request, caller } => {
                let ticket = self.tickets.mint();
                let progress = self.server.start_as(&orbital, *request, caller);
                self.settle(ticket, Origin::Request, progress);
                ticket
            }
            PortIn::Boot { side, entity_id } => {
                let boot = self.tickets.mint();
                for (orbital, request) in self.server.boot_requests(side, entity_id.as_deref()) {
                    let ticket = self.tickets.mint();
                    let progress = self.server.start_boot(&orbital, request);
                    self.settle(ticket, Origin::Boot { orbital }, progress);
                }
                // The tick clock starts at boot on every host: the first pass captures the instant.
                self.tick_pass(now_ms);
                boot
            }
            PortIn::Completion { site, key, outcome } => {
                let ticket = self.tickets.mint();
                let program = self.server.kernel().deferred_ask_is_programs(&site.trait_name, &key);
                let authority = super::server::Minted::completion(self.server.kernel().completion_is_outside(&site.trait_name, &key), program);
                match self.server.completion_request(super::server::CompletionWire::Os { site: (&site).into(), key: key.clone(), outcome: outcome.into() }) {
                    Ok(Some((orbital, request))) => {
                        let progress = self.server.start_released(&orbital, request, authority);
                        self.settle(ticket, Origin::Completion { key }, progress);
                    }
                    Ok(None) => tracing::debug!(key = %key, trait_name = %site.trait_name, "a completion whose call site routes no event for its outcome"),
                    Err(error) => tracing::warn!(key = %key, %error, "a completion the kernel could not read"),
                }
                ticket
            }
            PortIn::Answer { flight, replies } => {
                let owner = self.tickets.by_flight.remove(&flight);
                let (ticket, origin) = owner.unwrap_or_else(|| (self.tickets.mint(), Origin::Request));
                let progress = self.server.resume(flight, replies);
                self.settle(ticket, origin, progress);
                ticket
            }
            PortIn::Wake => {
                let pass = self.tickets.mint();
                self.tick_pass(now_ms);
                self.server.wake_guests();
                for (key, orbital, request, authority) in self.server.released_completions() {
                    let ticket = self.tickets.mint();
                    let progress = self.server.start_released(&orbital, request, authority);
                    self.settle(ticket, Origin::Completion { key }, progress);
                }
                pass
            }
            PortIn::StreamOpened { client } => self.server.open_session_stream(&client),
            PortIn::StreamClosed { stream } => {
                self.server.close_session_stream(stream);
                stream
            }
        };
        while let Some((queued, progress)) = self.server.next() {
            let owner = self.tickets.by_queued.remove(&queued);
            match owner {
                Some((ticket, origin)) => self.settle(ticket, origin, progress),
                None => tracing::error!(queued, "the kernel started queued work no port ticket holds"),
            }
        }
        let items = self.server.take_relayed();
        if !items.is_empty() {
            self.tickets.out.push_back(PortOut::Relayed { items });
        }
        let in_ms = self.server.next_wake_in_ms(now_ms);
        self.tickets.out.push_back(PortOut::NextWake { in_ms });
        ticket
    }

    /// One pass of the program's ticks at `now_ms`: each tick due starts under a ticket of its own.
    fn tick_pass(&mut self, now_ms: u64) {
        for (orbital, fired) in self.server.tick_pass(now_ms) {
            for fired in fired {
                let ticket = self.tickets.mint();
                let request = super::server::tick_request(&fired);
                // The program's own firing, opened as the kernel's other own requests are.
                let progress = self.server.start_boot(&orbital, request);
                let origin = Origin::Tick { orbital: orbital.clone(), trait_name: fired.trait_name, tick: fired.tick };
                self.settle(ticket, origin, progress);
            }
        }
    }

    /// The oldest output not yet taken.
    pub fn take(&mut self) -> Option<PortOut> {
        self.tickets.out.pop_front()
    }

    fn settle(&mut self, ticket: u64, origin: Origin, progress: Result<ServerProgress, ServerRefusal>) {
        let tickets = &mut self.tickets;
        match progress {
            Ok(ServerProgress::Done(response)) => tickets.out.push_back(PortOut::Reply { ticket, origin, result: Ok(response) }),
            Ok(ServerProgress::Await { flight, requests }) => {
                tickets.by_flight.insert(flight, (ticket, origin));
                tickets.out.push_back(PortOut::Asks { ticket, flight, requests });
            }
            Ok(ServerProgress::Queued { ticket: queued }) => {
                tickets.by_queued.insert(queued, (ticket, origin));
            }
            Err(refusal) => tickets.out.push_back(PortOut::Reply { ticket, origin, result: Err(refusal) }),
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    fn port() -> HostPort {
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "device", "typeContractVersion": 1,
            "orbitals": [{ "name": "Main", "entity": { "name": "Line", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Waiter", "linkedEntity": "Line",
                    "stateMachine": { "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                        "events": [{ "key": "INIT", "name": "INIT" }],
                        "transitions": [{ "from": "off", "to": "on", "event": "INIT" }] } }],
                "pages": [{ "name": "Device", "path": "", "protocol": "boot", "traits": [{ "ref": "Waiter" }] }] }]
        }))
        .unwrap();
        HostPort::new(EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap())
    }

    // G-ORBITAL-CORE-485: posting and taking are exclusive, so no second poster can drain ahead of a ticket's record.
    const _: fn(&mut HostPort, PortIn, u64) -> u64 = HostPort::post;
    const _: fn(&mut HostPort) -> Option<PortOut> = HostPort::take;

    #[test]
    fn an_answer_for_a_ticket_the_port_never_issued_is_reported() {
        let mut port = port();
        let ticket = port.post(PortIn::Answer { flight: 41, replies: Vec::new() }, 0);
        let out = port.take();
        assert!(matches!(&out, Some(PortOut::Reply { ticket: told, result: Err(_), .. }) if *told == ticket), "{out:?}");
    }

    fn own_dispatch(effect: serde_json::Value) -> HostPort {
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{ "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                        { "from": "idle", "to": "idle", "event": "DONE" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                    { "name": "Target", "linkedEntity": "Note", "emits": [{ "event": "NOTE_SAVED" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HIT", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "NOTE_SAVED" } }]] }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] }))
        .unwrap();
        HostPort::new(EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap())
    }

    /// `GO`, then at most three wakes while the kernel names an immediate one: the relayed events and the last instant.
    fn go_and_wake(port: &mut HostPort) -> (Vec<String>, Option<u64>) {
        let request = EventRequest { event: "GO".to_string(), target_trait: Some("Asker".to_string()), ..Default::default() };
        port.post(PortIn::Request { orbital: "Desk".to_string(), request: Box::new(request), caller: RequestCaller::default() }, 0);
        let (mut events, mut next) = (Vec::new(), None);
        for _ in 0..=3 {
            while let Some(out) = port.take() {
                match out {
                    PortOut::Relayed { items } => events.extend(items.into_iter().map(|item| item.event.to_string())),
                    PortOut::NextWake { in_ms } => next = in_ms,
                    PortOut::Reply { result, .. } => assert!(result.is_ok(), "{result:?}"),
                    PortOut::Asks { requests, .. } => panic!("a self dispatch asks the host nothing: {requests:?}"),
                }
            }
            if next != Some(0) {
                break;
            }
            port.post(PortIn::Wake, 0);
        }
        (events, next)
    }

    // EXEC-DIST-9: published items leave the port once, so the zero wake they name ends.
    #[test]
    fn a_self_dispatchs_live_items_leave_the_port_once_and_the_zero_wake_ends() {
        let mut port = own_dispatch(serde_json::json!(["program/dispatch", "Desk.Target.HIT", {}, { "emit": { "success": "DONE", "failure": "REFUSED" } }]));
        let (events, next) = go_and_wake(&mut port);
        assert_eq!(next, None);
        assert_eq!(events, ["NOTE_SAVED", "NOTE_SAVED"], "the asker's own and every other connection's");
    }

    #[test]
    fn control_a_dispatch_with_no_live_items_relays_nothing_from_the_port() {
        let mut port = own_dispatch(serde_json::json!(["log", "go"]));
        assert_eq!(go_and_wake(&mut port), (Vec::new(), None));
    }

    #[test]
    fn r3_a_boot_the_port_posted_is_the_kernels_own_mount() {
        let mut port = port();
        port.post(PortIn::Boot { side: ProtocolSide::Start, entity_id: None }, 0);
        assert_eq!(port.server().get_state("Waiter", None), "on");
    }

    #[test]
    fn control_r3_a_request_posted_on_the_port_naming_no_session_is_not_the_program() {
        let mut port = own_dispatch(serde_json::json!(["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "DONE", "failure": "REFUSED" } }]));
        let request = EventRequest { event: "GO".to_string(), target_trait: Some("Asker".to_string()), ..Default::default() };
        port.post(PortIn::Request { orbital: "Desk".to_string(), request: Box::new(request), caller: RequestCaller::default() }, 0);
        let out = port.take();
        assert!(matches!(&out, Some(PortOut::Reply { result: Ok(response), .. }) if format!("{response:?}").contains("denied")), "{out:?}");
    }

    /// A boot-only `Writer` whose `INIT` and `GO` defer a keyed call, whose `DONE` writes a row only the program may
    /// create, and whose background tick writes one too.
    fn program_writer() -> HostPort {
        let call = serde_json::json!(["call-service", "svc", "work", {}, { "key": "k1", "emit": { "success": "DONE", "failure": "FAILED" } }]);
        let write = serde_json::json!(["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "SAVED", "failure": "DENIED" } }]);
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "create_policy": ["=", "@user.program", true],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{ "name": "Writer", "linkedEntity": "Note",
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [write.clone()] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }, { "name": "denied" }],
                        "events": [{ "key": "INIT", "name": "INIT" }, { "key": "GO", "name": "GO" }, { "key": "DONE", "name": "DONE" }, { "key": "FAILED", "name": "FAILED" }, { "key": "SAVED", "name": "SAVED" }, { "key": "DENIED", "name": "DENIED" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [call.clone()] },
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [call] },
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [write] },
                            { "from": "idle", "to": "saved", "event": "SAVED" },
                            { "from": "idle", "to": "denied", "event": "DENIED" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] }] }))
        .unwrap();
        HostPort::new(EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap())
    }

    /// Answer the one deferred call the port asks for, then post its completion.
    fn defer_and_complete(port: &mut HostPort) {
        let mut deferred = 0;
        while let Some(out) = port.take() {
            if let PortOut::Asks { flight, requests, .. } = out {
                deferred += requests.len();
                let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: crate::resumable::IoAnswer::ServiceDeferred }).collect();
                port.post(PortIn::Answer { flight, replies }, 0);
            }
        }
        assert_eq!(deferred, 1);
        let site = CallSite {
            orbital: None,
            trait_name: "Writer".to_string(),
            follow_on: false,
            entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
            emit: crate::resumable::CallRoutes { success: Some("DONE".to_string()), ..Default::default() },
        };
        port.post(PortIn::Completion { site, key: "k1".to_string(), outcome: Ok(Value::Null) }, 0);
    }

    #[test]
    fn r3_a_port_completion_of_a_programs_deferred_ask_runs_as_the_program() {
        let mut port = program_writer();
        port.post(PortIn::Boot { side: ProtocolSide::Start, entity_id: None }, 0);
        defer_and_complete(&mut port);
        assert_eq!(port.server().get_state("Writer", None), "saved");
    }

    #[test]
    fn control_r3_a_port_completion_of_a_viewers_deferred_ask_is_not_the_program() {
        let mut port = program_writer();
        let request = EventRequest { event: "GO".to_string(), target_trait: Some("Writer".to_string()), ..Default::default() };
        port.post(PortIn::Request { orbital: "Main".to_string(), request: Box::new(request), caller: RequestCaller::default() }, 0);
        defer_and_complete(&mut port);
        assert_ne!(port.server().get_state("Writer", None), "saved");
    }

    #[test]
    fn r3_a_tick_the_port_fired_runs_as_the_program() {
        let mut port = program_writer();
        port.post(PortIn::Wake, 0);
        port.post(PortIn::Wake, 1000);
        assert_eq!(port.server().get_state("Writer", None), "saved");
    }

    #[test]
    fn control_r3_a_tick_not_yet_due_on_the_port_writes_nothing() {
        let mut port = program_writer();
        port.post(PortIn::Wake, 0);
        port.post(PortIn::Wake, 500);
        assert_eq!(port.server().get_state("Writer", None), "idle");
    }

    #[test]
    fn control_a_boot_the_port_posted_is_replied_without_a_refusal() {
        let mut port = port();
        port.post(PortIn::Boot { side: ProtocolSide::Start, entity_id: None }, 0);
        let out = port.take();
        assert!(matches!(&out, Some(PortOut::Reply { origin: Origin::Boot { orbital }, result: Ok(_), .. }) if orbital == "Main"), "{out:?}");
    }
}
