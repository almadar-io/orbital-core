//! Host twins for the client role (EXEC-DIST-2, -4, -6, -10, -17). No `.lolo` twin plans client legs, so the check is
//! between the hosts that drive the one native client kernel: the web host over wasm (`kernel-client.ts`: `planDispatch`,
//! `sendLegs`, `settleMount`, `foldHostDispatch`, transcribed step for step as `Web`) and the Rust client
//! (`ClientKernel` through its bridge). Each case of `client_legs/cases.json` runs against a real embedded host on both
//! topologies. What the web host posts is pinned in `client_legs/golden.json`; what its kernel answered it is in
//! `client_legs/web-replay.json` (and its copy in the web shell's `test/fixtures`, which `client-leg-parity.test.ts` replays through `planDispatch`).
//! `ORB_UPDATE_CLIENT_LEGS_GOLDEN=1` rewrites both files in place (any other value names the directory to write them
//! to); the twin and the cases' own expectations are never rewritten. Each client sets its session up as a real one
//! does (EXEC-DIST-19, G-CROSS-706): its first refused request mounts, and the retry follows.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::client::bridge::{HostTopology, ServerBridge};
use orbital_core_runtime::client::http::{BridgeError, PushedDispatch};
use orbital_core_runtime::client::ClientKernel;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::wire::{AppliedWire, DispatchWire};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, FoldProgress, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use orbital_core_runtime::DispatchMode;
use serde_json::{json, Map, Value as Json};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const CLIENT: &str = "tab";
const UPDATE: &str = "ORB_UPDATE_CLIENT_LEGS_GOLDEN";
/// How `EmbeddedServer::start` refuses a request for a session it does not hold (`server.rs` `admit`).
const SESSION_ENDED: &str = "SESSION_ENDED";
const SKIPPED_HOST_STEP: &str = "a host that carries no circuit state holds no session to run a completion in (EXEC-DIST-5)";

#[derive(Clone, Copy)]
enum Topology {
    /// The host takes the circuit state each leg carries (stateless, EXEC-DIST-5).
    Carrying,
    /// The host holds the circuit state (EXEC-DIST-2, -11).
    Stateful,
}

impl Topology {
    const ALL: [Topology; 2] = [Topology::Carrying, Topology::Stateful];

    fn key(self) -> &'static str {
        match self {
            Topology::Carrying => "carrying",
            Topology::Stateful => "stateful",
        }
    }

    fn holds_state(self) -> bool {
        matches!(self, Topology::Stateful)
    }
}

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/exec_dist/client_legs")
}

fn web_replay_copy() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../orbital-shell-typescript/renderers/web/test/fixtures/web-replay.json")
}

fn read(name: &str) -> Json {
    let path = dir().join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} ({UPDATE}=1 cargo test -p orbital-core-runtime --test it client_leg_parity writes it)", path.display()));
    serde_json::from_str(&text).unwrap()
}

fn cases() -> Vec<Json> {
    read("cases.json")["cases"].as_array().unwrap().clone()
}

fn to_json<T: serde::Serialize>(value: &T) -> Json {
    serde_json::to_value(value).unwrap()
}

fn schema(program: &Json) -> OrbitalSchema {
    from_json_value(program).unwrap()
}

fn strings(value: &Json) -> Vec<String> {
    value.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
}

fn trait_names(program: &Json) -> Vec<String> {
    program["orbitals"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|orbital| orbital["traits"].as_array().cloned().unwrap_or_default())
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn seeds_of(traits: &[String]) -> Vec<MountSeed> {
    traits.iter().map(|t| MountSeed { r#trait: t.clone(), event: LifecycleEvent::Init }).collect()
}

fn payload_of(input: &Json) -> Value {
    input.get("payload").map(|p| from_json_value(p).unwrap()).unwrap_or(Value::Null)
}

/// A dispatch the host runs on its own for this client (a completion), as the case names it.
fn host_request(input: &Json) -> EventRequest {
    EventRequest {
        event: input["event"].as_str().unwrap().to_string(),
        target_trait: Some(input["trait"].as_str().unwrap().to_string()),
        client_id: Some(CLIENT.to_string()),
        ..Default::default()
    }
}

fn pushed_of(input: &Json) -> (String, EventRequest, EventResponse) {
    (
        input["orbital"].as_str().unwrap().to_string(),
        serde_json::from_value(input["request"].clone()).unwrap(),
        serde_json::from_value(input["response"].clone()).unwrap(),
    )
}

/// The fixture host's store: no rows, every write taken as sent.
fn answer_io(request: IoRequest) -> IoAnswer {
    match request {
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        IoRequest::CreateRow { data, .. } | IoRequest::WriteRow { data, .. } => IoAnswer::Row(Ok(data)),
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(Vec::new())),
        IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("the fixture host only lists".to_string()),
        IoRequest::WriteRows { .. } => IoAnswer::WriteUnsupported("the fixture host writes one row at a time".to_string()),
        IoRequest::DeleteRow { .. } => IoAnswer::Deleted(Ok(())),
        other => panic!("the fixture host answers no {other:?}"),
    }
}

fn run(host: &EmbeddedServer, orbital: &str, request: EventRequest) -> Result<EventResponse, String> {
    let mut progress = host.start(orbital, request)?;
    loop {
        match progress {
            ServerProgress::Done(response) => return Ok(response),
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply { id: pending.id, answer: answer_io(pending.request) })
                    .collect();
                progress = host.resume(flight, replies)?;
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

/// A host of `case`'s program; the client sets its own session up.
fn host_of(case: &Json, topology: Topology) -> EmbeddedServer {
    let program = case.get("hostProgram").unwrap_or(&case["program"]);
    let host = EmbeddedServer::new(schema(program)).unwrap();
    host.set_stateful(topology.holds_state());
    host
}

fn refused(orbital: &str, request: &EventRequest) -> Json {
    json!({ "orbital": orbital, "request": to_json(request), "refused": true })
}

fn answered(answer: &EventResponse) -> Json {
    let states: BTreeMap<&str, &str> = answer.states.iter().map(|(t, s)| (t.as_str(), s.as_str())).collect();
    json!({ "success": answer.success, "states": states })
}

fn posted(orbital: &str, request: &EventRequest, answer: &EventResponse) -> Json {
    json!({ "orbital": orbital, "request": to_json(request), "answer": answered(answer) })
}

/// Keys in order, so the files read the same on every write.
fn sorted(value: &Json) -> Json {
    match value {
        Json::Object(fields) => {
            let mut entries: Vec<(&String, &Json)> = fields.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            Json::Object(entries.into_iter().map(|(k, v)| (k.clone(), sorted(v))).collect())
        }
        Json::Array(items) => Json::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// A kernel answer as the replay hands it to the web shell: posting reads no frames, and the shell would paint them.
fn replayable(mut value: Json) -> Json {
    strip_frames(&mut value);
    value
}

fn strip_frames(value: &mut Json) {
    match value {
        Json::Object(fields) => {
            if fields.contains_key("success") && fields.contains_key("transitioned") {
                fields.remove("frames");
            }
            fields.values_mut().for_each(strip_frames);
        }
        Json::Array(items) => items.iter_mut().for_each(strip_frames),
        _ => {}
    }
}

/// One request to post and what folding its answer needs (`PlannedLeg` in `kernel-client.ts`).
struct Planned {
    orbital: String,
    leg: EventRequest,
    keeps_state: bool,
    already: Vec<(String, String)>,
    flight: u64,
    optimistic: bool,
}

impl Planned {
    fn follow_on(orbital: String, leg: EventRequest, flight: u64) -> Self {
        Self { orbital, leg, keeps_state: true, already: Vec::new(), flight, optimistic: false }
    }
}

/// What one step of the web host did: its posts, and the kernel's answers the web shell's replay hands back in order.
#[derive(Default)]
struct Took {
    posts: Vec<Json>,
    wire: Option<Json>,
    stateful_legs: Vec<Json>,
    reseed_legs: Vec<Json>,
    folds: Vec<Json>,
    flights: Vec<u64>,
    answers: Vec<Json>,
    sent: Vec<Json>,
}

impl Took {
    /// A request the host answered (`answer`) or refused as a session it does not hold (`None`).
    fn record(&mut self, orbital: &str, request: &EventRequest, answer: Option<&EventResponse>) {
        self.posts.push(match answer {
            Some(answer) => posted(orbital, request, answer),
            None => refused(orbital, request),
        });
        self.sent.push(json!({ "orbital": orbital, "request": to_json(request) }));
        self.answers.push(answer.map(|a| replayable(to_json(a))).unwrap_or(Json::Null));
    }
}

/// The web host (`createKernelClient`) over the embedded kernel it drives through wasm.
struct Web {
    client: EmbeddedKernel,
    host: EmbeddedServer,
    carries: bool,
    /// `mountedSeeds`: the seeds each orbital mounted, in first-mount order, which a refused session mounts again.
    mounted: RefCell<Vec<(String, Vec<MountSeed>)>>,
}

impl Web {
    fn new(case: &Json, topology: Topology) -> Self {
        Self {
            client: EmbeddedKernel::new(schema(&case["program"]), CLIENT).unwrap(),
            host: host_of(case, topology),
            carries: !topology.holds_state(),
            mounted: RefCell::new(Vec::new()),
        }
    }

    fn fold(&self, flight: u64, answer: EventResponse, already: &[(String, String)]) -> AppliedWire {
        match self.client.fold_in_order(flight, answer, already.iter().cloned().collect()) {
            Ok(FoldProgress::Applied(applied)) => *applied,
            Ok(FoldProgress::Queued { ticket }) => panic!("the answer was queued behind an older flight (ticket {ticket})"),
            Err(e) => panic!("the fold failed: {e}"),
        }
    }

    /// `foldAnswer`: an answer folded with nothing already delivered.
    fn fold_answer(&self, flight: u64, answer: EventResponse, took: &mut Took) -> AppliedWire {
        let applied = self.fold(flight, answer, &[]);
        took.folds.push(replayable(to_json(&applied)));
        applied
    }

    /// `transport.send`: the host's answer; a refusal (`Err`) is recorded by the caller's choice.
    fn post(&self, orbital: &str, request: &EventRequest) -> Result<EventResponse, String> {
        match run(&self.host, orbital, request.clone()) {
            Err(refusal) if !refusal.starts_with(SESSION_ENDED) => panic!("the host refused {}: {refusal}", request.event),
            other => other,
        }
    }

    /// `sendReseeding`: a request the host refuses for its session mounts again (the seeds of `orbital`, else of every
    /// orbital this client mounted, else an empty `$MOUNT`), each answer folded, then is sent once more. The answer
    /// returned is not recorded yet.
    fn send(&self, orbital: &str, request: &EventRequest, flight: u64, took: &mut Took) -> EventResponse {
        if let Ok(answer) = self.post(orbital, request) {
            return answer;
        }
        took.record(orbital, request, None);
        let mounted: Vec<(String, Vec<MountSeed>)> = self.mounted.borrow().iter().filter(|(_, seeds)| !seeds.is_empty()).cloned().collect();
        let own: Vec<(String, Vec<MountSeed>)> = mounted.iter().filter(|(o, _)| o == orbital).cloned().collect();
        if !own.is_empty() {
            own.iter().for_each(|(o, seeds)| self.remount(o, seeds, flight, took));
        } else if !mounted.is_empty() {
            mounted.iter().for_each(|(o, seeds)| self.remount(o, seeds, flight, took));
        } else {
            self.mount_opened_route(orbital, request.client_id.clone(), flight, took);
        }
        self.post(orbital, request).unwrap_or_else(|refusal| panic!("{} refused twice: {refusal}", request.event))
    }

    /// `remount`.
    fn remount(&self, orbital: &str, seeds: &[MountSeed], flight: u64, took: &mut Took) {
        let leg = self.client.reseed_leg(seeds, None);
        took.reseed_legs.push(to_json(&leg));
        let answer = self.post(orbital, &leg).unwrap_or_else(|refusal| panic!("a mount was refused: {refusal}"));
        took.record(orbital, &leg, Some(&answer));
        self.fold_answer(flight, answer, took);
    }

    /// `mountOpenedRoute`: this harness opens no route.
    fn mount_opened_route(&self, orbital: &str, client_id: Option<String>, flight: u64, took: &mut Took) {
        let empty = EventRequest { event: "$MOUNT".to_string(), client_id, ..self.client.reseed_leg(&[], None) };
        let answer = self.post(orbital, &empty).unwrap_or_else(|refusal| panic!("an empty mount was refused: {refusal}"));
        took.record(orbital, &empty, Some(&answer));
        if answer.success {
            self.fold_answer(flight, answer, took);
        }
    }

    /// `resyncFrames`: the frames the host numbered past the version this kernel holds, folded (EXEC-DIST-7).
    fn resync(&self, orbital: &str, client_id: Option<String>, since: u64, flight: u64, took: &mut Took) {
        let request = EventRequest { client_id, ..self.client.frames_since_leg(since) };
        let answer = self.send(orbital, &request, flight, took);
        took.record(orbital, &request, Some(&answer));
        if answer.success {
            self.fold_answer(flight, answer, took);
        }
    }

    /// `sendLegs`: each leg shaped for the topology, posted, folded; the legs a fold owes follow in order.
    fn send_legs(&self, legs: Vec<Planned>, took: &mut Took) {
        let mut queue: VecDeque<Planned> = legs.into();
        while let Some(planned) = queue.pop_front() {
            let sent = if planned.keeps_state {
                planned.leg.clone()
            } else {
                let shaped = self.client.stateful_leg(planned.leg.clone());
                took.stateful_legs.push(json!({ "from": to_json(&planned.leg), "to": to_json(&shaped) }));
                shaped
            };
            let answer = self.send(&planned.orbital, &sent, planned.flight, took);
            assert!(
                answer.success || !planned.optimistic,
                "a refused leg of an optimistic dispatch rolls back, which this harness does not carry: {:?}",
                answer.error
            );
            took.record(&planned.orbital, &sent, Some(&answer));
            let applied = self.fold(planned.flight, answer, &planned.already);
            took.folds.push(replayable(to_json(&applied)));
            for routed in applied.server_legs {
                queue.push_back(Planned::follow_on(routed.orbital, routed.leg, planned.flight));
            }
            if let Some(resync) = applied.resync {
                self.resync(&planned.orbital, sent.client_id.clone(), resync.since, planned.flight, took);
            }
        }
    }

    /// `planDispatch`.
    fn plan(&self, wire: &DispatchWire) -> Vec<Planned> {
        let optimistic = matches!(wire.mode, DispatchMode::RuntimeOptimistic);
        if !wire.server_legs.is_empty() {
            let flight = wire.flight.expect("a wire that owes a leg carries a flight");
            return wire
                .server_legs
                .iter()
                .map(|routed| Planned {
                    orbital: routed.orbital.clone(),
                    leg: routed.leg.clone(),
                    keeps_state: self.carries || matches!(wire.mode, DispatchMode::HybridClientOnly),
                    already: wire.already_delivered.clone(),
                    flight,
                    optimistic,
                })
                .collect();
        }
        match (&wire.stateful_leg, self.carries) {
            (Some(stateful), false) => vec![Planned {
                orbital: stateful.orbital.clone(),
                leg: stateful.leg.clone(),
                keeps_state: true,
                already: wire.already_delivered.clone(),
                flight: wire.flight.expect("a wire that owes a leg carries a flight"),
                optimistic,
            }],
            _ => Vec::new(),
        }
    }

    /// `dispatchOne` and `settleDispatch`.
    fn dispatch(&self, trait_name: &str, event: &str, payload: Value, took: &mut Took) {
        let wire = self
            .client
            .dispatch(trait_name, None, event, payload)
            .unwrap_or_else(|e| panic!("{trait_name}.{event}: {e}"));
        took.wire = Some(replayable(to_json(&wire)));
        self.send_legs(self.plan(&wire), took);
        if let Some(flight) = wire.flight {
            self.client.end_flight(flight);
        }
    }

    /// `dispatchMount` and `settleMount`: the topology's groups in flight order, then the hops.
    fn mount(&self, traits: &[String], took: &mut Took) {
        self.client.mount(traits.to_vec());
        let mount = self
            .client
            .dispatch_mount(&seeds_of(traits), None, Value::Null)
            .unwrap_or_else(|e| panic!("mount {traits:?}: {e}"));
        assert!(mount.failed.is_none(), "a seed failed: {:?}", mount.failed.as_ref().map(|f| &f.message));
        assert!(mount.announced.is_none(), "the harness opens no route");
        took.wire = Some(replayable(to_json(&mount)));
        {
            let mut mounted = self.mounted.borrow_mut();
            for wire in &mount.seeds {
                let at = match mounted.iter().position(|(orbital, _)| *orbital == wire.orbital) {
                    Some(at) => at,
                    None => {
                        mounted.push((wire.orbital.clone(), Vec::new()));
                        mounted.len() - 1
                    }
                };
                if !mounted[at].1.iter().any(|seed| seed.r#trait == wire.seed.trait_name) {
                    mounted[at].1.push(MountSeed { r#trait: wire.seed.trait_name.clone(), event: LifecycleEvent::Init });
                }
            }
        }
        let groups =if self.carries { &mount.legs } else { &mount.stateful_legs };
        let mut planned: Vec<(u64, Vec<usize>, Planned)> = groups
            .iter()
            .map(|group| {
                let answered: Vec<usize> = mount
                    .seeds
                    .iter()
                    .enumerate()
                    .filter(|(_, wire)| group.seeds.iter().any(|s| s.trait_name == wire.seed.trait_name && s.event == wire.seed.event))
                    .map(|(i, _)| i)
                    .collect();
                let flight = answered
                    .iter()
                    .filter_map(|i| mount.seeds[*i].flight)
                    .min()
                    .expect("a mount group's seeds carry a flight");
                let optimistic = answered.iter().any(|i| matches!(mount.seeds[*i].mode, DispatchMode::RuntimeOptimistic));
                let leg = Planned {
                    orbital: group.orbital.clone(),
                    leg: group.leg.clone(),
                    keeps_state: true,
                    already: group.already_delivered.clone(),
                    flight,
                    optimistic,
                };
                (flight, answered, leg)
            })
            .collect();
        planned.sort_by_key(|(flight, _, _)| *flight);
        for (i, wire) in mount.seeds.iter().enumerate() {
            if !planned.iter().any(|(_, answered, _)| answered.contains(&i)) {
                if let Some(flight) = wire.flight {
                    self.client.end_flight(flight);
                }
            }
        }
        for (_, answered, leg) in planned {
            self.send_legs(vec![leg], took);
            for i in answered {
                if let Some(flight) = mount.seeds[i].flight {
                    self.client.end_flight(flight);
                }
            }
        }
        for hop in &mount.hops {
            let flight = self.client.open_flight();
            took.flights.push(flight);
            self.send_legs(vec![Planned::follow_on(hop.orbital.clone(), hop.leg.clone(), flight)], took);
            self.client.end_flight(flight);
        }
        for wire in &mount.seeds {
            if let Some(flight) = wire.flight {
                self.client.end_flight(flight);
            }
        }
    }

    /// `foldHostDispatch`: a dispatch the host ran on its own, folded; the legs the fold owes are posted.
    fn push(&self, orbital: &str, response: EventResponse, took: &mut Took) {
        if !response.success {
            return;
        }
        let flight = self.client.open_flight();
        took.flights.push(flight);
        let applied = self.fold_answer(flight, response, took);
        let owed = applied.server_legs.into_iter().map(|routed| Planned::follow_on(routed.orbital, routed.leg, flight)).collect();
        self.send_legs(owed, took);
        if let Some(resync) = applied.resync {
            self.resync(orbital, Some(resync.session), resync.since, flight, took);
        }
        self.client.end_flight(flight);
    }

    /// One case step: its transcript entry, and its replay entry for the web shell.
    fn step(&self, step: &Json) -> (Json, Json) {
        let mut took = Took::default();
        let mut transcript = Map::new();
        let mut replay = Map::new();
        if let Some(traits) = step.get("mount") {
            let traits = strings(traits);
            self.mount(&traits, &mut took);
            replay.insert("kind".into(), json!("mount"));
            replay.insert("traits".into(), json!(traits));
        } else if let Some(input) = step.get("dispatch") {
            let (trait_name, event) = (input["trait"].as_str().unwrap(), input["event"].as_str().unwrap());
            self.dispatch(trait_name, event, payload_of(input), &mut took);
            replay.insert("kind".into(), json!("dispatch"));
            replay.insert("trait".into(), json!(trait_name));
            replay.insert("event".into(), json!(event));
            if let Some(payload) = input.get("payload") {
                replay.insert("payload".into(), payload.clone());
            }
        } else if let Some(input) = step.get("host") {
            let orbital = input["orbital"].as_str().unwrap();
            let request = host_request(input);
            if self.carries {
                transcript.insert("host".into(), json!({ "skipped": SKIPPED_HOST_STEP }));
                replay.insert("kind".into(), json!("host"));
            } else {
                let answer = run(&self.host, orbital, request.clone()).unwrap_or_else(|refusal| panic!("the host refused {}: {refusal}", request.event));
                transcript.insert("host".into(), posted(orbital, &request, &answer));
                if step["fold"].as_bool() == Some(true) {
                    replay.insert("kind".into(), json!("push"));
                    replay.insert("orbital".into(), json!(orbital));
                    replay.insert("request".into(), to_json(&request));
                    replay.insert("response".into(), replayable(to_json(&answer)));
                    self.push(orbital, answer, &mut took);
                } else {
                    replay.insert("kind".into(), json!("host"));
                }
            }
        } else if let Some(input) = step.get("push") {
            let (orbital, request, response) = pushed_of(input);
            replay.insert("kind".into(), json!("push"));
            replay.insert("orbital".into(), json!(orbital));
            replay.insert("request".into(), to_json(&request));
            replay.insert("response".into(), replayable(to_json(&response)));
            self.push(&orbital, response, &mut took);
        } else {
            panic!("a step is a mount, a dispatch, a host or a push: {step}");
        }
        transcript.insert("posted".into(), Json::Array(took.posts));
        if replay["kind"] != json!("host") {
            if let Some(wire) = took.wire {
                replay.insert("wire".into(), wire);
            }
            replay.insert("statefulLegs".into(), Json::Array(took.stateful_legs));
            replay.insert("reseedLegs".into(), Json::Array(took.reseed_legs));
            replay.insert("folds".into(), Json::Array(took.folds));
            replay.insert("flights".into(), json!(took.flights));
            replay.insert("answers".into(), Json::Array(took.answers));
            replay.insert("sent".into(), Json::Array(took.sent));
        }
        (Json::Object(transcript), Json::Object(replay))
    }
}

fn run_web(case: &Json, topology: Topology) -> (Json, Json) {
    let web = Web::new(case, topology);
    let (steps, replay): (Vec<Json>, Vec<Json>) = case["steps"].as_array().unwrap().iter().map(|step| web.step(step)).unzip();
    let client: BTreeMap<String, String> = trait_names(&case["program"])
        .into_iter()
        .map(|t| {
            let state = web.client.kernel().host_turn(None).snapshot_trait(&t, None).state;
            (t, state)
        })
        .collect();
    (json!({ "steps": steps, "client": client }), Json::Array(replay))
}

/// The host behind the Rust client's bridge: every request it posts is recorded, under the client id the cases use.
struct HostBridge {
    host: EmbeddedServer,
    posts: Mutex<Vec<Json>>,
    topology: HostTopology,
}

impl ServerBridge for HostBridge {
    fn register(&self, _schema: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        Ok(self.topology)
    }

    fn send_event_with_options(
        &self,
        _orbital: &str,
        event: &str,
        _entity_id: Option<&str>,
        _trait_name: Option<&str>,
        _payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        panic!("the Rust client posts whole requests; it sent {event} without one")
    }

    fn send_request(&self, orbital: &str, request: &EventRequest) -> Result<EventResponse, BridgeError> {
        let mut sent = request.clone();
        if sent.client_id.is_some() {
            sent.client_id = Some(CLIENT.to_string());
        }
        match run(&self.host, orbital, sent.clone()) {
            Ok(answer) => {
                self.posts.lock().unwrap().push(posted(orbital, &sent, &answer));
                Ok(answer)
            }
            Err(refusal) if refusal.starts_with(SESSION_ENDED) => {
                self.posts.lock().unwrap().push(refused(orbital, &sent));
                Err(BridgeError::SessionEnded(refusal))
            }
            Err(refusal) => panic!("the host refused {}: {refusal}", sent.event),
        }
    }
}

/// The Rust client (desktop, terminal) over the same kind of host.
struct Native {
    client: ClientKernel,
    bridge: Arc<HostBridge>,
    carries: bool,
}

impl Native {
    fn new(case: &Json, topology: Topology) -> Self {
        let declared = if topology.holds_state() { HostTopology::HoldsCircuitState } else { HostTopology::CarriesCircuitState };
        let bridge = Arc::new(HostBridge { host: host_of(case, topology), posts: Mutex::new(Vec::new()), topology: declared });
        let client = ClientKernel::new(schema(&case["program"]), Some(Arc::clone(&bridge) as Arc<dyn ServerBridge>)).unwrap();
        Self { client, bridge, carries: !topology.holds_state() }
    }

    fn push(&self, orbital_name: String, request: EventRequest, response: EventResponse) {
        self.client
            .fold_host_dispatch(&PushedDispatch { orbital_name, request, response })
            .unwrap_or_else(|e| panic!("the pushed dispatch did not fold: {e:?}"));
    }

    fn step(&self, step: &Json) -> Json {
        let mut transcript = Map::new();
        if let Some(traits) = step.get("mount") {
            let traits = strings(traits);
            self.client.mount(traits.iter().cloned());
            let begun = self.client.begin_mount(&seeds_of(&traits), Value::Null).unwrap_or_else(|e| panic!("mount {traits:?}: {e:?}"));
            self.client.settle_mount(&begun).unwrap_or_else(|e| panic!("mount {traits:?}: {e:?}"));
        } else if let Some(input) = step.get("dispatch") {
            let (trait_name, event) = (input["trait"].as_str().unwrap(), input["event"].as_str().unwrap());
            self.client
                .dispatch(trait_name, None, event, payload_of(input))
                .unwrap_or_else(|e| panic!("{trait_name}.{event}: {e:?}"));
        } else if let Some(input) = step.get("host") {
            let orbital = input["orbital"].as_str().unwrap();
            let request = host_request(input);
            if self.carries {
                transcript.insert("host".into(), json!({ "skipped": SKIPPED_HOST_STEP }));
            } else {
                let answer = run(&self.bridge.host, orbital, request.clone()).unwrap_or_else(|refusal| panic!("the host refused {}: {refusal}", request.event));
                transcript.insert("host".into(), posted(orbital, &request, &answer));
                if step["fold"].as_bool() == Some(true) {
                    self.push(orbital.to_string(), request, answer);
                }
            }
        } else if let Some(input) = step.get("push") {
            let (orbital, request, response) = pushed_of(input);
            self.push(orbital, request, response);
        } else {
            panic!("a step is a mount, a dispatch, a host or a push: {step}");
        }
        let posts = std::mem::take(&mut *self.bridge.posts.lock().unwrap());
        transcript.insert("posted".into(), Json::Array(posts));
        Json::Object(transcript)
    }
}

fn run_native(case: &Json, topology: Topology) -> Json {
    let native = Native::new(case, topology);
    let steps: Vec<Json> = case["steps"].as_array().unwrap().iter().map(|step| native.step(step)).collect();
    let client: BTreeMap<String, String> = trait_names(&case["program"])
        .into_iter()
        .map(|t| {
            let state = native.client.snapshot_trait(&t, None).state;
            (t, state)
        })
        .collect();
    json!({ "steps": steps, "client": client })
}

fn pretty(value: &Json) -> String {
    serde_json::to_string_pretty(&sorted(value)).unwrap()
}

/// Step by step, so a difference names the case and the step.
fn assert_same(case: &Json, what: &str, got: &Json, want: &Json) {
    let name = case["name"].as_str().unwrap();
    let (got_steps, want_steps) = (got["steps"].as_array().unwrap(), want["steps"].as_array().unwrap());
    for (i, (g, w)) in got_steps.iter().zip(want_steps).enumerate() {
        assert!(g == w, "{name} step {i} ({}): {what} differs\n--- got\n{}\n--- want\n{}", case["steps"][i], pretty(g), pretty(w));
    }
    assert_eq!(got_steps.len(), want_steps.len(), "{name}: {what}");
    assert!(got["client"] == want["client"], "{name}: {what}: client states\n--- got\n{}\n--- want\n{}", pretty(&got["client"]), pretty(&want["client"]));
}

fn event_and_target(post: &Json) -> Json {
    json!([post["request"]["event"], post["request"].get("targetTrait").cloned().unwrap_or(Json::Null)])
}

/// The case's own expectations, each taken from the test it pins.
fn check_expectations(case: &Json, web: &BTreeMap<&str, Json>) {
    let name = case["name"].as_str().unwrap();
    for expect in case["expect"].as_array().unwrap() {
        let topologies: Vec<&str> = match expect["topology"].as_str().unwrap() {
            "both" => vec!["carrying", "stateful"],
            one => vec![one],
        };
        let at = expect["step"].as_u64().unwrap() as usize;
        for topology in topologies {
            let step = &web[topology]["steps"][at];
            let posts = step["posted"].as_array().unwrap();
            if let Some(want) = expect.get("posts") {
                // The legs: answered requests addressed to a trait (a refused try, a mount and a `$FRAMES` name none).
                let legs = posts.iter().filter(|p| p.get("refused").is_none() && p["request"].get("targetTrait").is_some());
                let got = Json::Array(legs.map(event_and_target).collect());
                assert_eq!(&got, want, "{name} ({topology}) step {at} posts\n{}", pretty(step));
            }
            if let Some(want) = expect.get("answered").and_then(Json::as_object) {
                for (trait_name, state) in want {
                    let last = posts.iter().rev().find_map(|post| post["answer"]["states"].get(trait_name));
                    assert_eq!(last, Some(state), "{name} ({topology}) step {at}: the host's {trait_name}\n{}", pretty(step));
                }
            }
        }
    }
}

#[test]
fn every_case_posts_what_the_test_it_pins_asserts() {
    for case in cases() {
        let web: BTreeMap<&str, Json> = Topology::ALL.into_iter().map(|t| (t.key(), run_web(&case, t).0)).collect();
        check_expectations(&case, &web);
    }
}

#[test]
fn the_rust_client_posts_what_the_web_host_posts_to_a_host_that_carries_the_circuit_state() {
    for case in cases() {
        let (web, _) = run_web(&case, Topology::Carrying);
        assert_same(&case, "the Rust client against the web host", &run_native(&case, Topology::Carrying), &web);
    }
}

#[test]
fn the_rust_client_posts_what_the_web_host_posts_to_a_host_that_holds_the_circuit_state() {
    for case in cases() {
        let (web, _) = run_web(&case, Topology::Stateful);
        assert_same(&case, "the Rust client against the web host", &run_native(&case, Topology::Stateful), &web);
    }
}

#[test]
fn control_a_case_posts_differently_to_a_host_that_holds_the_circuit_state() {
    let case = cases().into_iter().find(|c| c["name"] == json!("shop-stateful-leg")).unwrap();
    let carrying = run_web(&case, Topology::Carrying).0;
    let stateful = run_web(&case, Topology::Stateful).0;
    assert_ne!(carrying["steps"][0], stateful["steps"][0], "the comparison sees the stateful leg");
}

#[test]
fn the_client_legs_golden_and_the_web_replay_are_current() {
    let mut golden = Map::new();
    let mut replay = Map::new();
    for case in cases() {
        let name = case["name"].as_str().unwrap().to_string();
        let (mut by_topology, mut replays) = (Map::new(), Map::new());
        for topology in Topology::ALL {
            let (transcript, replayed) = run_web(&case, topology);
            by_topology.insert(topology.key().into(), transcript);
            replays.insert(topology.key().into(), replayed);
        }
        golden.insert(name.clone(), Json::Object(by_topology));
        replay.insert(name, Json::Object(replays));
    }
    let files = [("golden.json", sorted(&Json::Object(golden))), ("web-replay.json", sorted(&Json::Object(replay)))];
    if let Ok(target) = std::env::var(UPDATE) {
        let target = if target == "1" { dir() } else { PathBuf::from(target) };
        for (name, value) in &files {
            std::fs::write(target.join(name), serde_json::to_string_pretty(value).unwrap() + "\n").unwrap();
        }
        std::fs::write(web_replay_copy(), serde_json::to_string_pretty(&files[1].1).unwrap() + "\n").unwrap();
        return;
    }
    let web_copy: Json = serde_json::from_str(&std::fs::read_to_string(web_replay_copy()).unwrap()).unwrap();
    assert!(web_copy == files[1].1, "the web shell's copy of web-replay.json differs from the kernel's ({UPDATE}=1 rewrites both)");
    for (file, value) in &files {
        let committed = read(file);
        for (name, current) in value.as_object().unwrap() {
            let pinned = committed.get(name).unwrap_or_else(|| panic!("{file} has no {name}: {UPDATE}=1 cargo test -p orbital-core-runtime --test it client_leg_parity"));
            assert!(pinned == current, "{file} {name} is stale ({UPDATE}=1 rewrites it; review the diff)\n--- now\n{}\n--- pinned\n{}", pretty(current), pretty(pinned));
        }
        assert_eq!(committed.as_object().unwrap().len(), value.as_object().unwrap().len(), "{file} pins a case cases.json no longer has");
    }
}
