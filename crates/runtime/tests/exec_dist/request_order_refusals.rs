// EXEC-CONC-8 through a client port and a server: a request refused before the kernel could read it, or by the end of its
// session, holds back nothing its client made after it.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::client::bridge::HostTopology;
use orbital_core_runtime::client::{BridgeError, ClientIn, ClientOut, ClientPort};
use orbital_core_runtime::effects::response::{EventRequest, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress, ServerRefusal};
use std::collections::BTreeMap;

fn program() -> OrbitalSchema {
    let click = |event: &str, mark: &str| serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": [["set", "@entity.log", ["str/concat", "@entity.log", mark]]] });
    let button = |event: &str| serde_json::json!({ "type": "button", "label": event, "action": event });
    from_json_value(&serde_json::json!({
        "name": "Clicks", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "log", "type": "string", "default": "" }] },
            "traits": [{ "name": "Desk", "linkedEntity": "Note", "dispatch": "server", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": [button("ONE"), button("TWO"), button("THREE")] }]] },
                    click("ONE", "1"), click("TWO", "2"), click("THREE", "3")] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }]
        }]
    }))
    .expect("the program parses")
}

/// A page and its server, whose requests reach it when the test says.
struct Page {
    port: ClientPort,
    server: EmbeddedServer,
    out: BTreeMap<u64, (u64, String, EventRequest)>,
    /// The server's ticket of each request it keeps waiting.
    held: BTreeMap<u64, u64>,
}

impl Page {
    fn mounted() -> Self {
        let port = ClientPort::new(program(), "tab", crate::support::SCHEDULER).unwrap();
        port.post_registered(Ok(HostTopology::HoldsCircuitState));
        let server = EmbeddedServer::new(program(), crate::support::SCHEDULER).unwrap();
        server.set_stateful(true);
        let mut page = Self { port, server, out: BTreeMap::new(), held: BTreeMap::new() };
        page.run();
        let seeds = vec![MountSeed { r#trait: "Desk".into(), event: LifecycleEvent::Init }];
        page.port.post(ClientIn::Mount { route: Some("/".into()), crumb: None, seeds, payload: None });
        page.run();
        page.settle();
        page
    }

    fn run(&mut self) {
        self.port.run(0);
        while let Some(out) = self.port.take() {
            if let ClientOut::Post { ask, orbital, leg } = out {
                self.out.insert(leg.order.as_ref().expect("a request names its place").number, (ask, orbital, *leg));
            }
        }
    }

    /// Click `event`; the number its request was given.
    fn click(&mut self, event: &str) -> u64 {
        self.port.post(ClientIn::Dispatch { trait_name: "Desk".into(), entity_id: None, event: event.into(), payload: None });
        self.run();
        *self.out.last_key_value().expect("the click is sent").0
    }

    /// Request `number` reaches the server, and every answer it can give then reaches the page.
    fn deliver(&mut self, number: u64) {
        let (_, orbital, leg) = self.out[&number].clone();
        let progress = self.server.start_client(&orbital, leg);
        self.progressed(number, progress);
        self.hear();
    }

    /// Every answer the server has for a request it kept waiting reaches the page.
    fn hear(&mut self) {
        while let Some((ticket, progress)) = self.server.next() {
            let number = self.held.iter().find(|(_, held)| **held == ticket).map(|(number, _)| *number).expect("the server answers a request it holds");
            self.held.remove(&number);
            self.progressed(number, progress);
        }
    }

    fn progressed(&mut self, number: u64, progress: Result<ServerProgress, ServerRefusal>) {
        let reply = match progress {
            Ok(ServerProgress::Done(response)) => Ok(response),
            Ok(ServerProgress::Queued { ticket }) => {
                self.held.insert(number, ticket);
                return;
            }
            Ok(other) => panic!("the program asks the host for nothing: {other:?}"),
            Err(refusal) if refusal.code == "SESSION_ENDED" => Err(BridgeError::SessionEnded(refusal.message)),
            Err(refusal) => Err(BridgeError::Refused { status: refusal.status, body: refusal.message }),
        };
        let (ask, ..) = self.out.remove(&number).unwrap();
        self.port.post_read_answer(ask, reply);
        self.run();
    }

    fn settle(&mut self) {
        while let Some(number) = self.out.keys().find(|number| !self.held.contains_key(number)).copied() {
            self.deliver(number);
        }
        assert!(self.held.is_empty(), "the server still holds {:?}", self.held);
    }

    fn log(&self) -> String {
        let row = self.server.kernel().host_turn(Some("tab")).snapshot_trait("Desk", None).entity;
        serde_json::to_value(&row).unwrap()["log"].as_str().unwrap_or_default().to_string()
    }
}

#[test]
fn a_request_refused_before_the_kernel_could_read_it_holds_back_none_made_after_it() {
    let mut page = Page::mounted();
    let (refused, held) = (page.click("ONE"), page.click("TWO"));
    page.deliver(held);
    assert!(page.held.contains_key(&held), "control: it waits for the click made first");
    // The host's door answers it; the kernel never hears of it.
    page.progressed(refused, Err(ServerRefusal { code: "INVALID_REQUEST", status: 400, message: "the body is cut short".into() }));
    page.settle();
    assert_eq!(page.log(), "2");
}

#[test]
fn the_mount_after_a_session_ended_with_clicks_waiting_runs_whatever_still_arrives() {
    let mut page = Page::mounted();
    let (late, held, last) = (page.click("ONE"), page.click("TWO"), page.click("THREE"));
    page.deliver(held);
    page.deliver(last);
    assert_eq!(page.held.len(), 2, "control: both wait for the click made first");
    page.server.kernel().free_session("tab");
    page.hear();
    assert!(page.held.is_empty(), "the end answers both");
    // The page folds answers in the order it asked, so it mounts again once the late click is answered.
    page.deliver(late);
    let mount = *page.out.last_key_value().expect("the page mounts again").0;
    assert!(mount > last);
    page.settle();
    assert_eq!(page.log().len(), 3, "every click ran once in the session mounted anew: {}", page.log());
}
