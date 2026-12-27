// G-ORBITAL-SHELL-RUST-052: the kernel releases a session's dispatch pushes in frame-seal order, whatever order they
// were published in; a response answered straight to the tab moves the order on without reordering a push. A host sends
// exactly the items the kernel hands back.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::client::bridge::HostTopology;
use orbital_core_runtime::client::{BridgeError, ClientIn, ClientOut, ClientPort};
use orbital_core_runtime::config::{KernelConfig, ProgramHalves};
use orbital_core_runtime::effects::response::{EventRequest, LegResidence, LifecycleEvent, MountSeed};
use orbital_core_runtime::effects::{EventResponse, FrameDelta, LiveBroadcastItem};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress, ServerRefusal};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const EPOCH: (u64, u32) = (1, 1);

fn kernel() -> Arc<RuntimeKernel> {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    RuntimeKernel::new(RuntimeEnvironment::Server, store, KernelConfig::new(crate::support::SCHEDULER))
}

fn push(epoch: (u64, u32), from: u64, to: u64) -> LiveBroadcastItem {
    let response: EventResponse = serde_json::from_value(serde_json::json!({
        "success": true,
        "frames": { "session": "tab-1", "epoch": { "boot": epoch.0, "life": epoch.1 }, "from": from, "to": to, "ops": [] }
    }))
    .unwrap();
    LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "DONE", &Value::Null, "", response, "tab-1")
}

fn direct(from: u64, to: u64) -> FrameDelta {
    serde_json::from_value(serde_json::json!({
        "session": "tab-1", "epoch": { "boot": EPOCH.0, "life": EPOCH.1 }, "from": from, "to": to, "ops": []
    }))
    .unwrap()
}

fn spans(items: &[LiveBroadcastItem]) -> Vec<(u64, u64)> {
    items
        .iter()
        .map(|item| {
            let delta = item.dispatch.as_ref().unwrap().response.frames.as_ref().unwrap();
            (delta.from, delta.to)
        })
        .collect()
}

#[test]
fn pushes_of_a_session_leave_in_frame_version_order_and_a_tab_folds_them_with_no_resync() {
    let kernel = kernel();
    let mut sent: Vec<(u64, u64)> = vec![(0, 1)];
    assert!(kernel.live_direct_answered(&direct(0, 1)).is_empty());
    let out = kernel.live_release(push(EPOCH, 2, 3));
    assert!(out.is_empty(), "the push whose earlier version is not out yet waits");
    sent.extend(spans(&kernel.live_release(push(EPOCH, 1, 2))));
    assert_eq!(sent, vec![(0, 1), (1, 2), (2, 3)], "the late push released the one behind it, in order");
    assert!(kernel.live_release(push(EPOCH, 4, 5)).is_empty());
    sent.push((3, 4));
    sent.extend(spans(&kernel.live_direct_answered(&direct(3, 4))));
    assert_eq!(sent, vec![(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)], "a direct answer advances the mark and frees the push behind it");
    let mut held = 0;
    let resyncs = sent
        .iter()
        .filter(|(from, to)| {
            let gap = *from != held;
            held = *to;
            gap
        })
        .count();
    assert_eq!(resyncs, 0, "folded in the order the kernel handed them the versions never skip");
}

#[test]
fn a_direct_response_ahead_of_an_unreleased_push_does_not_reorder_that_push() {
    let kernel = kernel();
    kernel.live_direct_answered(&direct(0, 1));
    assert!(kernel.live_release(push(EPOCH, 2, 3)).is_empty());
    assert!(kernel.live_direct_answered(&direct(3, 4)).is_empty(), "the direct (3, 4) does not carry the mark past the unpublished (1, 2)");
    assert_eq!(spans(&kernel.live_release(push(EPOCH, 1, 2))), vec![(1, 2), (2, 3)]);
}

#[test]
fn control_the_first_push_and_a_new_epoch_are_never_held() {
    let kernel = kernel();
    assert_eq!(spans(&kernel.live_release(push(EPOCH, 7, 8))), vec![(7, 8)], "nothing seen yet: nothing to wait for");
    assert_eq!(spans(&kernel.live_release(push((1, 2), 0, 1))), vec![(0, 1)], "a new epoch restarts the count");
}

#[test]
fn control_an_item_with_no_versioned_frames_is_released_at_once() {
    let kernel = kernel();
    let item = LiveBroadcastItem::call_message("ONE".to_string(), Value::Null, "Feed".to_string(), Some("tab-1".to_string()));
    assert_eq!(kernel.live_release(item.clone()), vec![item]);
}

#[test]
fn control_a_session_does_not_wait_on_another_sessions_versions() {
    let kernel = kernel();
    kernel.live_direct_answered(&direct(0, 1));
    let response: EventResponse = serde_json::from_value(serde_json::json!({
        "success": true,
        "frames": { "session": "tab-2", "epoch": { "boot": 1, "life": 1 }, "from": 5, "to": 6, "ops": [] }
    }))
    .unwrap();
    let other = LiveBroadcastItem::dispatched("Desk".to_string(), "Stage", "DONE", &Value::Null, "", response, "tab-2");
    assert_eq!(kernel.live_release(other).len(), 1);
}

// EXEC-CONC-8 with both real halves: a client port and a server, and between them a transport that delivers requests and
// answers in whatever order the test says. `Desk` writes down each click it runs, so its log is the order they ran in.

fn desk_program() -> OrbitalSchema {
    let button = |event: &str| serde_json::json!({ "type": "button", "label": event, "action": event });
    let shown = serde_json::json!(["render-ui", "main", { "type": "stack", "children": [
        button("ONE"), button("TWO"), button("THREE"), { "type": "typography", "content": ["str/concat", "log:", "@entity.log"] }] }]);
    let click = |event: &str, mark: &str| {
        serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": [["set", "@entity.log", ["str/concat", "@entity.log", mark]], shown] })
    };
    from_json_value(&serde_json::json!({
        "name": "Clicks", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "log", "type": "string", "default": "" }] },
            "traits": [{ "name": "Desk", "linkedEntity": "Note", "dispatch": "server", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [shown] },
                    click("ONE", "1"), click("TWO", "2"), click("THREE", "3")] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }]
        }]
    }))
    .expect("the program parses")
}

/// [`desk_program`] whose page also holds `Saver`: each of its clicks marks its log and stores it as a `Draft`, whose rows
/// the browser keeps.
fn saving_program() -> OrbitalSchema {
    let mut program = serde_json::to_value(desk_program()).unwrap();
    let button = |event: &str| serde_json::json!({ "type": "button", "label": event, "action": event });
    let shown = serde_json::json!(["render-ui", "main", { "type": "stack", "children": [button("SAVE_A"), button("SAVE_B")] }]);
    let save = |event: &str, mark: &str| {
        serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": [
            ["set", "@entity.log", ["str/concat", "@entity.log", mark]], ["persist", "create", "Draft", { "title": "@entity.log" }], shown] })
    };
    let shop = &mut program["orbitals"][0];
    shop["auxiliaryEntities"] = serde_json::json!([
        { "name": "Slip", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "log", "type": "string", "default": "" }] },
        { "name": "Draft", "persistence": "persistent", "collection": "drafts", "browser": true, "create_policy": true,
          "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] }]);
    shop["traits"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Saver", "linkedEntity": "Slip", "dispatch": "client", "stateMachine": {
        "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [shown] }, save("SAVE_A", "a"), save("SAVE_B", "b")] } }));
    shop["pages"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({ "ref": "Saver" }));
    from_json_value(&program).expect("the program parses")
}

type Reply = Result<EventResponse, BridgeError>;

struct Transport {
    program: OrbitalSchema,
    port: ClientPort,
    server: EmbeddedServer,
    /// The browser's own kernel over the rows it stores, and those rows; a request goes to it by its residence alone.
    store: EmbeddedServer,
    rows: Arc<InMemoryEntityCache>,
    /// The requests out, numbered as they were posted: the client's ask, the orbital and the request.
    out: BTreeMap<u64, (u64, String, EventRequest)>,
    posted: u64,
    /// The requests a kernel holds until their turn, by whether it is the store and its ticket.
    held: HashMap<(bool, u64), u64>,
    /// The kernels' answers on their way.
    answers: BTreeMap<u64, Reply>,
    inputs: Vec<u64>,
    outs: Vec<ClientOut>,
}

fn stored(leg: &EventRequest) -> bool {
    leg.residence == Some(LegResidence::Browser)
}

impl Transport {
    fn new() -> Self {
        Self::of(desk_program())
    }

    fn of(program: OrbitalSchema) -> Self {
        let port = ClientPort::reading_lazy(program.clone(), "tab", None, ProgramHalves::Split, crate::support::SCHEDULER).unwrap();
        port.post_registered(Ok(HostTopology::HoldsCircuitState));
        let rows = Arc::new(InMemoryEntityCache::new());
        let (server, store) = (Self::server_of(&program), Self::store_of(&program, &rows));
        let mut transport =
            Self { program, port, server, store, rows, out: BTreeMap::new(), posted: 0, held: HashMap::new(), answers: BTreeMap::new(), inputs: Vec::new(), outs: Vec::new() };
        transport.run();
        transport
    }

    fn server_of(program: &OrbitalSchema) -> EmbeddedServer {
        let server = EmbeddedServer::new(program.clone(), crate::support::SCHEDULER).unwrap();
        server.set_stateful(true);
        server
    }

    fn store_of(program: &OrbitalSchema, rows: &Arc<InMemoryEntityCache>) -> EmbeddedServer {
        EmbeddedServer::with_source(program.clone(), Arc::clone(rows) as Arc<dyn EntitySource>, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap()
    }

    /// A client whose page, `Saver` on it, is mounted: request 1 on the server and request 2 in the store.
    fn saving() -> Self {
        let mut transport = Self::of(saving_program());
        transport.port.kernel().embedded().state_browser_store();
        transport.input(ClientIn::Navigate { path: "/".into(), params: None, crumb: None, replace: None });
        assert_eq!(transport.out.values().map(|(.., leg)| stored(leg)).collect::<Vec<_>>(), [false, true], "control: the page opens a session in each kernel");
        transport.settle();
        assert_eq!(transport.ended(transport.inputs[0]), "done");
        let refused = transport.outs.iter().any(|out| matches!(out, ClientOut::Done { responses, .. } if responses.iter().any(|response| !response.success)));
        assert!(!refused, "each kernel takes the mount: {:?}", transport.outs);
        transport
    }

    fn save(&mut self, event: &str) -> u64 {
        self.input(ClientIn::Dispatch { trait_name: "Saver".into(), entity_id: None, event: event.into(), payload: None })
    }

    /// Each request out: whether it goes to the store, its number there and the floor it names.
    fn places(&self) -> Vec<(bool, u64, u64)> {
        self.out.values().map(|(_, _, leg)| (stored(leg), leg.order.as_ref().unwrap().number, leg.order.as_ref().unwrap().floor)).collect()
    }

    /// The titles stored, in the order they were written: each holds the one before it.
    fn drafts(&self) -> Vec<String> {
        let rows = self.rows.list("Draft").unwrap();
        let mut titles: Vec<String> = rows.iter().map(|row| serde_json::to_value(row).unwrap()["title"].as_str().unwrap().to_string()).collect();
        titles.sort_by_key(String::len);
        titles
    }

    /// The log of `trait_name` the client holds.
    fn shown(&self, trait_name: &str) -> String {
        let row = self.port.kernel().snapshot_trait(trait_name, None).entity;
        serde_json::to_value(&row).unwrap()["log"].as_str().unwrap_or_default().to_string()
    }

    /// Both kernels rest too, with `drafts` stored, and the client holds what each of them ran.
    fn stored_with(&mut self, log: &str, drafts: &[&str], ends: &[(u64, &str)]) {
        self.rests_with(log, ends);
        assert_eq!(self.drafts(), drafts, "what the store wrote");
        assert_eq!(self.shown("Desk"), log, "the store's frames leave the server's alone");
        assert_eq!(self.shown("Saver"), drafts.last().copied().unwrap_or_default(), "the client holds the store's frames");
    }

    /// A client whose page is mounted on the server: its next request is number 2.
    fn mounted() -> Self {
        let mut transport = Self::new();
        transport.mount();
        transport.deliver(1);
        transport.answer(1);
        assert_eq!(transport.log(), "", "control: nothing was clicked yet");
        transport
    }

    fn run(&mut self) {
        self.port.run(0);
        while let Some(out) = self.port.take() {
            match out {
                ClientOut::Post { ask, orbital, leg } => {
                    assert!(leg.order.is_some(), "a request names its place: {leg:?}");
                    self.posted += 1;
                    self.out.insert(self.posted, (ask, orbital, *leg));
                }
                out => self.outs.push(out),
            }
        }
    }

    fn input(&mut self, input: ClientIn) -> u64 {
        let number = self.port.post(input);
        self.inputs.push(number);
        self.run();
        number
    }

    fn click(&mut self, event: &str) -> u64 {
        self.input(ClientIn::Dispatch { trait_name: "Desk".into(), entity_id: None, event: event.into(), payload: None })
    }

    fn mount(&mut self) -> u64 {
        let seeds = vec![MountSeed { r#trait: "Desk".into(), event: LifecycleEvent::Init }];
        self.input(ClientIn::Mount { route: Some("/".into()), crumb: None, seeds, payload: None })
    }

    fn events(&self) -> Vec<(u64, &str)> {
        self.out.iter().map(|(number, (_, _, leg))| (*number, leg.event.as_str())).collect()
    }

    /// Request `number` reaches the kernel it runs on, which answers what it now can.
    fn deliver(&mut self, number: u64) {
        let Some((_, orbital, leg)) = self.out.get(&number).cloned() else { panic!("request {number} is not out: {:?}; {:?}", self.events(), self.outs) };
        let to_store = stored(&leg);
        let progress = self.kernel(to_store).start_client(&orbital, leg);
        self.progressed(to_store, number, progress);
        while let Some((ticket, progress)) = self.kernel(to_store).next() {
            let number = self.held.remove(&(to_store, ticket)).expect("a kernel answers a request it holds");
            self.progressed(to_store, number, progress);
        }
    }

    fn kernel(&self, store: bool) -> &EmbeddedServer {
        if store { &self.store } else { &self.server }
    }

    fn progressed(&mut self, store: bool, number: u64, progress: Result<ServerProgress, ServerRefusal>) {
        let reply = match progress {
            Ok(ServerProgress::Done(response)) => Ok(response),
            Ok(ServerProgress::Queued { ticket }) => {
                self.held.insert((store, ticket), number);
                return;
            }
            Ok(ServerProgress::Await { .. }) => panic!("the program asks the host for nothing"),
            Err(refusal) if refusal.code == "SESSION_ENDED" => Err(BridgeError::SessionEnded(refusal.message)),
            Err(refusal) => Err(BridgeError::Refused { status: refusal.status, body: refusal.message }),
        };
        // A copy of a request is answered to nobody: the client hears the first answer.
        self.answers.entry(number).or_insert(reply);
    }

    /// The answer to request `number` reaches the client.
    fn answer(&mut self, number: u64) {
        let reply = self.answers.remove(&number).unwrap_or_else(|| panic!("the server has not answered {number}: held {:?}", self.held));
        let (ask, ..) = self.out.remove(&number).unwrap();
        self.port.post_read_answer(ask, reply);
        self.run();
    }

    /// The transport gives up on request `number`.
    fn lose(&mut self, number: u64) {
        let (ask, ..) = self.out.remove(&number).unwrap();
        self.port.post_read_answer(ask, Err(BridgeError::Network("offline".into())));
        self.run();
    }

    fn restart_server(&mut self) {
        self.server = Self::server_of(&self.program);
    }

    /// The store's kernel starts anew over the rows it kept.
    fn restart_store(&mut self) {
        self.store = Self::store_of(&self.program, &self.rows);
    }

    /// Carry everything still on its way, in order, until both sides rest.
    fn settle(&mut self) {
        loop {
            let waiting: Vec<u64> = self.held.values().copied().collect();
            if let Some(number) = self.answers.keys().next().copied() {
                self.answer(number);
            } else if let Some(number) = self.out.keys().find(|number| !waiting.contains(number)).copied() {
                self.deliver(number);
            } else {
                return;
            }
        }
    }

    fn log(&self) -> String {
        let row = self.server.kernel().host_turn(Some("tab")).snapshot_trait("Desk", None).entity;
        serde_json::to_value(&row).unwrap()["log"].as_str().unwrap_or_default().to_string()
    }

    /// The last log painted.
    fn painted(&self) -> String {
        let outs = serde_json::to_string(&self.outs).unwrap();
        let (_, last) = outs.rsplit_once("log:").expect("Desk was painted");
        last.split('"').next().unwrap().to_string()
    }

    /// How each input ended, once, and nothing told of an input the host never posted.
    fn ended(&self, input: u64) -> &'static str {
        let ends: Vec<&str> = self
            .outs
            .iter()
            .filter_map(|out| match out {
                ClientOut::Done { input: of, .. } if *of == input => Some("done"),
                ClientOut::Failed { input: of, .. } if *of == input => Some("failed"),
                _ => None,
            })
            .collect();
        assert_eq!(ends.len(), 1, "input {input} ended {ends:?}: {:?}", self.outs);
        ends[0]
    }

    /// Both sides rest: every input is told of once, no other is, `log` is what ran and what is painted.
    fn rests_with(&mut self, log: &str, ends: &[(u64, &str)]) {
        self.settle();
        assert!(self.held.is_empty(), "the server still holds {:?}", self.held);
        assert!(self.out.is_empty() && self.answers.is_empty(), "still out: {:?}", self.events());
        for input in &self.inputs {
            let wanted = ends.iter().find(|(of, _)| of == input).map_or("done", |(_, end)| *end);
            assert_eq!(self.ended(*input), wanted, "input {input}: {:?}", self.outs);
        }
        let stray = self.outs.iter().find(|out| match out {
            ClientOut::Folded { input, .. } | ClientOut::Done { input, .. } | ClientOut::Failed { input, .. } => !self.inputs.contains(input),
            _ => false,
        });
        assert!(stray.is_none(), "told of an input nobody posted: {stray:?}");
        assert_eq!(self.log(), log, "what the server ran");
        assert_eq!(self.painted(), log, "what the client shows");
    }
}

#[test]
fn control_clicks_delivered_in_order_run_in_order() {
    let mut transport = Transport::mounted();
    transport.click("ONE");
    transport.click("TWO");
    transport.rests_with("12", &[]);
}

#[test]
fn a_click_that_arrives_before_the_one_made_first_runs_after_it() {
    let mut transport = Transport::mounted();
    transport.click("ONE");
    transport.click("TWO");
    transport.deliver(3);
    assert_eq!(transport.log(), "", "the second click waits for the first");
    transport.deliver(2);
    transport.rests_with("12", &[]);
}

#[test]
fn answers_returned_in_reverse_leave_the_last_click_painted() {
    let mut transport = Transport::mounted();
    for event in ["ONE", "TWO", "THREE"] {
        transport.click(event);
    }
    for number in 2..=4 {
        transport.deliver(number);
    }
    for number in (2..=4).rev() {
        transport.answer(number);
    }
    transport.rests_with("123", &[]);
}

#[test]
fn a_click_that_overtakes_its_mount_runs_after_it() {
    let mut transport = Transport::new();
    transport.mount();
    transport.click("ONE");
    transport.deliver(2);
    assert!(transport.answers.is_empty(), "the click waits for the mount: {:?}", transport.answers);
    transport.deliver(1);
    transport.rests_with("1", &[]);
}

#[test]
fn a_lost_click_frees_the_one_the_server_holds_behind_it() {
    let mut transport = Transport::mounted();
    let lost = transport.click("ONE");
    transport.click("TWO");
    let copy = transport.out[&2].clone();
    transport.deliver(3);
    transport.lose(2);
    assert_eq!(transport.events(), [(3, "TWO"), (4, "$FRAMES")], "the client tells of the loss");
    transport.rests_with("2", &[(lost, "failed")]);
    let late = transport.server.start_client(&copy.1, copy.2);
    assert!(late.is_err(), "a late copy of the lost click is refused");
    assert_eq!(transport.log(), "2");
}

/// Its request ran and only the answer was lost: the next click's answer finds the frames missing and fetches them.
#[test]
fn a_click_whose_answer_is_lost_still_shows_what_it_wrote() {
    let mut transport = Transport::mounted();
    let lost = transport.click("ONE");
    transport.click("TWO");
    transport.deliver(2);
    transport.deliver(3);
    transport.answers.remove(&2);
    transport.lose(2);
    transport.rests_with("12", &[(lost, "failed")]);
}

#[test]
fn a_second_copy_of_a_click_does_not_run_it_again() {
    let mut transport = Transport::mounted();
    transport.click("ONE");
    transport.click("TWO");
    transport.deliver(2);
    transport.deliver(2);
    transport.deliver(3);
    transport.deliver(3);
    transport.rests_with("12", &[]);
}

/// EXEC-DIST-19: the server started anew with three clicks out, which reach it last first. One mount sets the session up
/// again and the clicks run in the order they were made.
#[test]
fn three_clicks_out_when_the_server_restarts_run_in_order_after_one_mount() {
    let mut transport = Transport::mounted();
    for event in ["ONE", "TWO", "THREE"] {
        transport.click(event);
    }
    transport.restart_server();
    for number in (2..=4).rev() {
        transport.deliver(number);
    }
    for number in (2..=4).rev() {
        transport.answer(number);
    }
    assert_eq!(transport.events(), [(5, "INIT")], "one request mounts the page again");
    transport.rests_with("123", &[]);
}

/// The refused click counts on the page's own mount, which the server receives after it: that mount runs in its turn. The
/// click behind the mount was never refused, so it runs before the one made again.
#[test]
fn a_mount_that_arrives_after_a_refused_click_revives_the_session_for_it() {
    let mut transport = Transport::mounted();
    transport.click("ONE");
    transport.mount();
    transport.click("TWO");
    transport.restart_server();
    transport.deliver(2);
    transport.answer(2);
    transport.deliver(4);
    transport.deliver(3);
    transport.rests_with("21", &[]);
}

// EXEC-DIST-6: a program that stores rows in the browser has two kernels, each with a session of its own. A request's place
// is a fact of the one it goes to.

#[test]
fn requests_to_the_server_and_to_the_store_each_run_in_their_own_order() {
    let mut transport = Transport::saving();
    transport.click("ONE");
    transport.save("SAVE_A");
    transport.click("TWO");
    transport.save("SAVE_B");
    assert_eq!(transport.places(), [(false, 2, 2), (true, 2, 2), (false, 3, 2), (true, 3, 2)]);
    for number in (3..=6).rev() {
        transport.deliver(number);
    }
    for number in (3..=6).rev() {
        transport.answer(number);
    }
    transport.stored_with("12", &["a", "ab"], &[]);
}

#[test]
fn a_session_ended_in_the_store_is_set_up_again_there_and_nowhere_else() {
    let mut transport = Transport::saving();
    transport.click("ONE");
    transport.save("SAVE_A");
    transport.settle();
    transport.restart_store();
    transport.save("SAVE_B");
    transport.click("TWO");
    transport.deliver(5);
    transport.answer(5);
    assert_eq!(transport.places(), [(false, 3, 3), (true, 4, 4)], "one mount, in the store: {:?}", transport.events());
    transport.stored_with("12", &["a", "ab"], &[]);
}

#[test]
fn a_session_ended_on_the_server_is_set_up_again_there_and_nowhere_else() {
    let mut transport = Transport::saving();
    transport.click("ONE");
    transport.save("SAVE_A");
    transport.settle();
    transport.restart_server();
    transport.click("TWO");
    transport.save("SAVE_B");
    transport.deliver(5);
    transport.answer(5);
    assert_eq!(transport.places(), [(true, 3, 3), (false, 4, 4)], "one mount, on the server: {:?}", transport.events());
    transport.stored_with("2", &["a", "ab"], &[]);
}

#[test]
fn a_request_lost_to_one_kernel_does_not_hold_the_other() {
    let mut transport = Transport::saving();
    let lost = transport.click("ONE");
    transport.save("SAVE_A");
    transport.click("TWO");
    transport.deliver(4);
    assert!(transport.answers.contains_key(&4), "the store waits for no request to the server: {:?}", transport.held);
    transport.deliver(5);
    transport.lose(3);
    assert_eq!(transport.places().last(), Some(&(false, 4, 3)), "the server is told, not the store: {:?}", transport.places());
    transport.stored_with("2", &["a"], &[(lost, "failed")]);
}

#[test]
fn a_request_lost_to_the_store_is_told_to_the_store() {
    let mut transport = Transport::saving();
    let lost = transport.save("SAVE_A");
    transport.click("ONE");
    transport.save("SAVE_B");
    transport.deliver(5);
    assert!(!transport.answers.contains_key(&5), "control: the store holds it for the one before");
    transport.lose(3);
    assert_eq!(transport.places().last(), Some(&(true, 4, 3)), "{:?}", transport.places());
    transport.stored_with("1", &["ab"], &[(lost, "failed")]);
}

/// With no server the page's one kernel takes every request, whatever residence it states.
#[test]
fn a_client_with_no_server_counts_its_requests_as_one() {
    let port = ClientPort::new(saving_program(), "tab", crate::support::SCHEDULER).unwrap();
    port.kernel().embedded().state_browser_store();
    port.post_registered(Ok(HostTopology::HoldsCircuitState));
    port.post(ClientIn::Navigate { path: "/".into(), params: None, crumb: None, replace: None });
    port.post(ClientIn::Dispatch { trait_name: "Saver".into(), entity_id: None, event: "SAVE_A".into(), payload: None });
    port.post(ClientIn::Dispatch { trait_name: "Desk".into(), entity_id: None, event: "ONE".into(), payload: None });
    port.run(0);
    let posted = std::iter::from_fn(|| port.take()).filter_map(|out| match out {
        ClientOut::Post { leg, .. } => Some((stored(&leg), leg.order.expect("a request names its place"))),
        _ => None,
    });
    let posted: Vec<_> = posted.collect();
    assert_eq!(posted.iter().map(|(store, place)| (*store, place.number, place.floor)).collect::<Vec<_>>(), [(false, 1, 1), (true, 2, 1), (true, 3, 1), (false, 4, 1)]);
    assert!(posted.iter().all(|(_, place)| place.by == posted[0].1.by));
}
