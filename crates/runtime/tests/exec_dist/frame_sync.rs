// K5 (EXEC-DIST-7): versioned delta frames with one reconciliation owner. The server half: a seal sends each written
// field as its frame holds it now, every delta names its record's epoch, and a record keeps a bounded log so a client a
// few versions behind is sent the missing deltas merged, not a snapshot. The client half (S3, S4) is pinned here by the
// interleavings it must survive, each driving the real client kernel against the real embedded server; those that a
// later slice fixes are ignored until it lands, naming it.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::frame_delta::FrameEpoch;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::{FrameDelta, FrameOp, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::wire::DispatchWire;
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::{json, Value as Json};
use std::collections::{BTreeMap, HashSet};

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

fn program(value: Json) -> OrbitalSchema {
    from_json_value(&value).unwrap()
}

/// Run `request` to its end, answering every host ask the fixtures make; `Err` when the host refuses it.
fn drive(host: &EmbeddedServer, orbital: &str, request: EventRequest) -> Result<EventResponse, String> {
    let mut progress = host.start(orbital, request)?;
    loop {
        match progress {
            ServerProgress::Done(response) => return Ok(response),
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match pending.request {
                            IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                            IoRequest::CreateRow { data, .. } => IoAnswer::Row(Ok(data)),
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                            other => panic!("the fixture asks for {other:?}"),
                        },
                    })
                    .collect();
                progress = host.resume(flight, replies)?;
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn run(host: &EmbeddedServer, orbital: &str, request: EventRequest) -> EventResponse {
    drive(host, orbital, request).expect("the host runs the request")
}

fn to(client: &str, target: &str, event: &str, payload: Json) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some(target.to_string()),
        client_id: Some(client.to_string()),
        payload: Some(from_json_value(&payload).unwrap()),
        ..Default::default()
    }
}

fn frames_since(host: &EmbeddedServer, orbital: &str, client: &str, since: u64) -> EventResponse {
    run(host, orbital, EventRequest { client_id: Some(client.to_string()), frames_since: Some(since), ..Default::default() })
}

/// Set `client`'s session up as a client of frame protocol 2 does: an empty mount that declares it.
fn mount_v2(host: &EmbeddedServer, orbital: &str, client: &str) {
    let request = EventRequest { client_id: Some(client.to_string()), mount: Some(Vec::new()), frames_protocol: 2, ..Default::default() };
    host.start(orbital, request).expect("an empty mount sets the session up");
}

fn frames_since_v2(host: &EmbeddedServer, orbital: &str, client: &str, since: u64) -> EventResponse {
    run(host, orbital, EventRequest { client_id: Some(client.to_string()), frames_since: Some(since), frames_protocol: 2, ..Default::default() })
}

fn delta(response: &EventResponse) -> &FrameDelta {
    response.frames.as_ref().expect("the response carries frames")
}

fn folded(deltas: &[&FrameDelta]) -> Json {
    let mut frames = BTreeMap::new();
    for delta in deltas {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()
}

/// What the client's kernel shows of `trait_name`'s frame.
fn shown(client: &EmbeddedKernel, trait_name: &str) -> Json {
    serde_json::to_value(client.kernel().program_turn().snapshot_trait(trait_name, None).entity).unwrap()
}

/// What the host's session `client` holds of `trait_name`: its state and frame.
fn held(host: &EmbeddedServer, client: &str, trait_name: &str) -> (String, Json) {
    let turn = host.kernel().host_turn(Some(client));
    let snapshot = turn.snapshot_trait(trait_name, None);
    (snapshot.state, serde_json::to_value(snapshot.entity).unwrap())
}

/// A posted leg and the flight its answer folds under: the web host's `planDispatch` (`kernel-client.ts`).
struct Posted {
    leg: EventRequest,
    orbital: String,
    flight: Option<u64>,
    delivered: HashSet<(String, String)>,
}

/// The legs `wire` owes a host that holds the circuit state, shaped the way the web host shapes them.
fn legs_of(client: &EmbeddedKernel, wire: &DispatchWire) -> Vec<Posted> {
    let delivered: HashSet<(String, String)> = wire.already_delivered.iter().cloned().collect();
    let shaped: Vec<(String, EventRequest)> = if !wire.server_legs.is_empty() {
        wire.server_legs.iter().map(|routed| (routed.orbital.clone(), client.stateful_leg(routed.leg.clone()))).collect()
    } else {
        wire.stateful_leg.iter().map(|stateful| (stateful.orbital.clone(), stateful.leg.clone())).collect()
    };
    shaped
        .into_iter()
        .map(|(orbital, leg)| Posted {
            flight: wire.flight,
            leg,
            orbital,
            delivered: delivered.clone(),
        })
        .collect()
}

fn fold(client: &EmbeddedKernel, posted: &Posted, answer: &EventResponse) {
    client.apply_server_response_since(answer, &posted.delivered, posted.flight).unwrap();
}

/// Fold `answer` as a push and follow a resync it asks for with the host's `$FRAMES` answer, as every client does.
fn fold_push(client: &EmbeddedKernel, host: &EmbeddedServer, orbital: &str, answer: &EventResponse) {
    let applied = client.apply_server_response(answer, &HashSet::new()).unwrap();
    if let Some(resync) = applied.resync {
        let snapshot = frames_since(host, orbital, &resync.session, resync.since);
        client.apply_server_response(&snapshot, &HashSet::new()).unwrap();
    }
}

fn init(t: &str) -> MountSeed {
    MountSeed { r#trait: t.to_string(), event: LifecycleEvent::Init }
}

/// The client mounts `traits` the way the web host does: its stateful legs posted and their answers folded.
fn mount_client(host: &EmbeddedServer, client: &EmbeddedKernel, traits: &[&str]) {
    client.mount(traits.iter().map(|t| t.to_string()).collect());
    let seeds: Vec<MountSeed> = traits.iter().map(|t| init(t)).collect();
    let mount = client.dispatch_mount(&seeds, None, Value::Null).unwrap();
    assert!(mount.failed.is_none(), "{:?}", mount.failed);
    for posted in &mount.stateful_legs {
        let answer = run(host, &posted.orbital, posted.leg.clone());
        client.apply_server_response(&answer, &HashSet::new()).unwrap();
    }
}

/// The `Log.seq` an answer's frame delta sets.
fn sent_seq(answer: &EventResponse) -> Option<f64> {
    answer.frames.iter().flat_map(|delta| delta.ops.iter()).find_map(|op| match op {
        FrameOp::Set { frames } => frames.iter().find(|(frame, _)| frame == "Log").and_then(|(_, fields)| fields.get("seq")?.as_number()),
        FrameOp::Put { frame, fields } if frame == "Log" => fields.get("seq")?.as_number(),
        _ => None,
    })
}

fn number(value: &Json) -> f64 {
    value.as_f64().unwrap_or_else(|| panic!("a number: {value}"))
}

// ---------------------------------------------------------------------------------------------
// The writer program (`frame_versions`' fixture): one private frame, two fields
// ---------------------------------------------------------------------------------------------

fn writer() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "v", "type": "string" }, { "name": "w", "type": "string" }] },
            "traits": [{ "name": "Writer", "linkedEntity": "Doc",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "SET_V", "effects": [["set", "@entity.v", "@payload.v"]] },
                        { "from": "idle", "to": "idle", "event": "SET_W", "effects": [["set", "@entity.w", "@payload.w"]] }
                    ] } }]
        }]
    }))
}

fn write(host: &EmbeddedServer, field: &str, value: &str) -> EventResponse {
    let event = if field == "v" { "SET_V" } else { "SET_W" };
    run(host, "Main", to("tab", "Writer", event, json!({ field: value })))
}

fn epoch_of(delta: &FrameDelta) -> FrameEpoch {
    *delta.epoch.as_deref().expect("a versioned delta names its record's epoch")
}

// ---------------------------------------------------------------------------------------------
// S2: the server half
// ---------------------------------------------------------------------------------------------

/// Interleaving 8 (EXEC-QUEUE-11): D1 writes x=1 and parks on a keyed call; D2 of the same session
/// writes x=2 and seals; D1's later seal must not send x=1, or the client shows 1 while the server holds 2.
fn parked_writer() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "x", "type": "number", "default": 0.0 }] },
            "traits": [{ "name": "Writer", "linkedEntity": "Doc",
                "emits": [{ "event": "ASK", "scope": "internal" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.x", 1.0], ["emit", "ASK", {}]] },
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [["call-service", "slow", "work", {}, { "key": "job", "emit": { "success": "DONE" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [] },
                        { "from": "idle", "to": "idle", "event": "SET", "effects": [["set", "@entity.x", 2.0]] }
                    ] } }]
        }]
    }))
}

#[test]
fn a_parked_dispatchs_seal_sends_the_value_its_frame_holds_now() {
    let host = EmbeddedServer::new(parked_writer()).unwrap();
    crate::support::mount_session(&host, "Main", "tab");
    let (flight, requests) = match host.start("Main", to("tab", "Writer", "GO", json!({}))).unwrap() {
        ServerProgress::Await { flight, requests } => (flight, requests),
        ServerProgress::Done(done) => panic!("GO parks on its keyed call: {done:?}"),
        ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
    };
    let second = match host.start("Main", to("tab", "Writer", "SET", json!({}))).unwrap() {
        ServerProgress::Done(second) => second,
        _ => panic!("a keyed call holds no process: SET runs while GO is parked"),
    };
    let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
    let first = match host.resume(flight, replies).unwrap() {
        ServerProgress::Done(first) => first,
        _ => panic!("GO ends once its call answers"),
    };
    let (_, server) = held(&host, "tab", "Writer");
    assert_eq!(number(&server["x"]), 2.0, "control: the later SET is the frame's value");
    let mut deltas = vec![delta(&second)];
    deltas.extend(first.frames.as_ref());
    let client = folded(&deltas);
    assert_eq!(number(&client["Writer"]["x"]), 2.0, "the client folds GO's seal after SET's: {:?}", first.frames);
}

/// Today any client behind the record is answered a whole snapshot; a protocol 2 client is answered the deltas it
/// missed, merged from the record's log.
#[test]
fn an_out_of_order_push_costs_the_missing_deltas_not_a_snapshot() {
    let host = EmbeddedServer::new(writer()).unwrap();
    mount_v2(&host, "Main", "tab");
    let first = write(&host, "v", "one");
    write(&host, "w", "two");
    let third = write(&host, "v", "three");
    assert_eq!((delta(&third).from, delta(&third).to), (2, 3));
    let answer = frames_since_v2(&host, "Main", "tab", 1);
    let missing = delta(&answer);
    assert!(!missing.is_snapshot(), "a client one version behind is not sent everything: {missing:?}");
    assert_eq!((missing.from, missing.to), (1, 3));
    assert_eq!(missing.ops, vec![FrameOp::Set { frames: vec![("Writer".into(), from_json_value(&json!({ "w": "two", "v": "three" })).unwrap())] }]);
    assert_eq!(missing.epoch, delta(&first).epoch);
    let all = folded(&[delta(&first), missing]);
    assert_eq!((all["Writer"]["v"].clone(), all["Writer"]["w"].clone()), (json!("three"), json!("two")));
}

#[test]
fn a_client_behind_the_log_gets_one_snapshot() {
    let host = EmbeddedServer::new(writer()).unwrap();
    mount_v2(&host, "Main", "tab");
    for n in 0..80 {
        write(&host, "v", &format!("v{n}"));
    }
    let behind = frames_since_v2(&host, "Main", "tab", 2);
    assert!(delta(&behind).is_snapshot() && delta(&behind).to == 80, "{:?}", behind.frames);
    let near = frames_since_v2(&host, "Main", "tab", 79);
    assert!(!delta(&near).is_snapshot() && (delta(&near).from, delta(&near).to) == (79, 80), "control: {:?}", near.frames);
}

#[test]
fn every_delta_to_a_protocol_2_client_names_its_records_epoch_and_a_new_record_has_another() {
    let host = EmbeddedServer::new(writer()).unwrap();
    mount_v2(&host, "Main", "tab");
    let stream = host.open_session_stream("tab");
    let one = write(&host, "v", "one");
    let two = write(&host, "v", "two");
    assert_eq!(epoch_of(delta(&one)), epoch_of(delta(&two)), "one record, one epoch");
    let current = frames_since_v2(&host, "Main", "tab", 2);
    assert_eq!(delta(&current).epoch, delta(&one).epoch);
    host.close_session_stream(stream);
    mount_v2(&host, "Main", "tab");
    let revived = write(&host, "v", "three");
    assert!(delta(&revived).is_snapshot(), "a revived session's record starts from nothing: {:?}", revived.frames);
    assert_ne!(epoch_of(delta(&revived)), epoch_of(delta(&one)), "a revived session is a new incarnation");
    let restarted = EmbeddedServer::new(writer()).unwrap();
    restarted.kernel().set_frames_boot(epoch_of(delta(&one)).boot + 1);
    mount_v2(&restarted, "Main", "tab");
    let after = write(&restarted, "v", "one");
    assert_eq!(epoch_of(delta(&after)).boot, epoch_of(delta(&one)).boot + 1, "the host's declared boot is the epoch's");
    assert_ne!(epoch_of(delta(&after)), epoch_of(delta(&one)), "a restarted server is a new incarnation");
}

#[test]
fn two_kernels_given_one_boot_number_their_records_alike() {
    let epoch = |boot| {
        let host = EmbeddedServer::new(writer()).unwrap();
        host.kernel().set_frames_boot(boot);
        mount_v2(&host, "Main", "tab");
        epoch_of(delta(&write(&host, "v", "one")))
    };
    assert_eq!(epoch(41), epoch(41));
    assert_ne!(epoch(41), epoch(42));
}

#[test]
fn a_client_naming_another_epoch_is_sent_a_snapshot() {
    let host = EmbeddedServer::new(writer()).unwrap();
    mount_v2(&host, "Main", "tab");
    let one = write(&host, "v", "one");
    write(&host, "v", "two");
    let mine = epoch_of(delta(&one));
    let other = FrameEpoch { boot: mine.boot.wrapping_add(1), life: mine.life };
    let turn = host.kernel().host_turn(Some("tab"));
    let theirs = turn.frames_since_at(1, Some(other)).expect("a record");
    assert!(theirs.is_snapshot(), "{theirs:?}");
    let ours = turn.frames_since_at(1, Some(mine)).expect("a record");
    assert!(!ours.is_snapshot() && ours.from == 1, "control: {ours:?}");
}

/// A client that declares no `framesProtocol` is sent byte for byte what it was sent before epochs: no `epoch` key,
/// and a client behind the record is sent the snapshot.
#[test]
fn a_protocol_1_client_receives_todays_wire() {
    let host = EmbeddedServer::new(writer()).unwrap();
    crate::support::mount_session(&host, "Main", "tab");
    write(&host, "v", "one");
    let second = write(&host, "v", "two");
    let wire = |delta: &FrameDelta| serde_json::to_value(delta).unwrap();
    assert_eq!(wire(delta(&second)), json!({ "session": "tab", "from": 1, "to": 2, "ops": [["set", { "Writer": { "v": "two" } }]] }));
    let current = frames_since(&host, "Main", "tab", 2);
    assert_eq!(wire(delta(&current)), json!({ "session": "tab", "from": 2, "to": 2, "ops": [] }));
    let behind = frames_since(&host, "Main", "tab", 1);
    assert!(delta(&behind).is_snapshot() && delta(&behind).epoch.is_none(), "{:?}", behind.frames);
    assert_eq!(table(&host, "viewRecordLogEntries"), 0, "a protocol 1 record keeps no log");
}

fn table(host: &EmbeddedServer, name: &str) -> u64 {
    let tables = serde_json::to_value(host.kernel().tables_fact()).unwrap();
    tables
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["table"] == json!(name)))
        .and_then(|row| row["entries"].as_f64())
        .unwrap_or_else(|| panic!("no `{name}` row: {tables}")) as u64
}

#[test]
fn an_ended_session_leaves_no_log() {
    let host = EmbeddedServer::new(writer()).unwrap();
    mount_v2(&host, "Main", "tab");
    let stream = host.open_session_stream("tab");
    write(&host, "v", "one");
    write(&host, "v", "two");
    assert!(table(&host, "viewRecordLogEntries") > 0 && table(&host, "viewRecordLogBytes") > 0, "control: the live record keeps a log");
    host.close_session_stream(stream);
    assert_eq!(host.kernel().view_records_held(), 0);
    assert_eq!((table(&host, "viewRecordLogEntries"), table(&host, "viewRecordLogBytes")), (0, 0), "the log went with its record");
}

// ---------------------------------------------------------------------------------------------
// Interleaving 1: a late answer after a newer prediction, and the fold base's two holes
// ---------------------------------------------------------------------------------------------

/// `Counter` is optimistic; its INC needs the host (a call), so it is predicted here and replayed there. `shared` makes
/// `Tally` a `[shared]` frame, which a leg to a stateful host carries; `clamp` adds the host's `Cap`, which sets `n` back
/// to 3 after every INC from its call's success route: the client runs `CAP` too (EXEC-DIST-2) but hands the call to the
/// leg, so only the host reaches `CAPPED` and the client's prediction is 4.
fn counter(shared: bool, clamp: bool) -> OrbitalSchema {
    let mut traits = vec![json!({ "name": "Counter", "linkedEntity": "Tally", "dispatch": "optimistic",
        "emits": [{ "event": "BUMPED", "scope": "internal" }],
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
            "transitions": [
                { "from": "ready", "to": "ready", "event": "INIT" },
                { "from": "ready", "to": "ready", "event": "INC", "effects": [
                    ["set", "@entity.n", ["+", "@entity.n", 1.0]], ["call-service", "svc", "op", {}], ["emit", "BUMPED", {}]] }] } })];
    if clamp {
        traits.push(json!({ "name": "Cap", "linkedEntity": "Tally",
            "listens": [{ "event": "BUMPED", "triggers": "CAP", "source": { "kind": "trait", "trait": "Counter" } }],
            "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                "transitions": [
                    { "from": "on", "to": "on", "event": "INIT" },
                    { "from": "on", "to": "on", "event": "CAP", "effects": [["call-service", "svc", "op", {}, { "emit": { "success": "CAPPED" } }]] },
                    { "from": "on", "to": "on", "event": "CAPPED", "effects": [["set", "@entity.n", 3.0]] }] } }));
    }
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "shared": shared, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0.0 }] },
            "traits": traits
        }]
    }))
}

fn counter_pair(shared: bool, clamp: bool) -> (EmbeddedServer, EmbeddedKernel) {
    let host = EmbeddedServer::new(counter(shared, clamp)).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Main", "tab");
    let client = EmbeddedKernel::new(counter(shared, clamp), "tab").unwrap();
    let traits: &[&str] = if clamp { &["Counter", "Cap"] } else { &["Counter"] };
    mount_client(&host, &client, traits);
    (host, client)
}

fn inc(client: &EmbeddedKernel) -> Vec<Posted> {
    let wire = client.dispatch("Counter", None, "INC", Value::Null).unwrap();
    let posted = legs_of(client, &wire);
    assert!(!posted.is_empty(), "INC owes the host its call");
    posted
}

/// Two INCs predicted before either answer folds; the first answer (n=1) must not paint over the newer prediction (2).
fn late_answer_after_a_newer_prediction(shared: bool) {
    let (host, client) = counter_pair(shared, false);
    let first = inc(&client);
    let second = inc(&client);
    assert_eq!(number(&shown(&client, "Counter")["n"]), 2.0, "two predicted INCs");
    let answers: Vec<Vec<EventResponse>> = [&first, &second]
        .iter()
        .map(|legs| legs.iter().map(|posted| run(&host, &posted.orbital, posted.leg.clone())).collect())
        .collect();
    for (posted, answer) in first.iter().zip(&answers[0]) {
        fold(&client, posted, answer);
    }
    assert_eq!(number(&shown(&client, "Counter")["n"]), 2.0, "the first answer (n=1) does not paint over the newer prediction");
    for (posted, answer) in second.iter().zip(&answers[1]) {
        fold(&client, posted, answer);
    }
    assert_eq!(number(&shown(&client, "Counter")["n"]), 2.0);
    assert_eq!(number(&held(&host, "tab", "Counter").1["n"]), 2.0);
}

/// A private frame's leg to a stateful host carries no row (`stateful_leg` keeps only `[shared]` rows), so the fold has
/// no base and the first answer's n=1 paints over the prediction 2 until the second answer lands.
#[test]
fn a_late_answer_after_a_newer_prediction_does_not_paint_over_it() {
    late_answer_after_a_newer_prediction(false);
}

/// A `[shared]` frame's leg carries its row, but only a `[client]` dispatch seeds the fold base with the row the client
/// shows; an optimistic one's base is the pre-dispatch row it carried (n=0), so the first
/// answer's n=1 is no echo of it and paints over the prediction 2.
#[test]
fn a_late_answer_to_a_shared_frame_does_not_paint_over_a_newer_prediction() {
    late_answer_after_a_newer_prediction(true);
}

/// The fold base's first hole: a host write equal to what the client carried (a clamp, a reset) is not an echo. The
/// host here clamps `n` to 3, so its answer to the second INC writes the 3 the client already holds as confirmed: the
/// record sends nothing (it holds 3), and a base filter would drop it as an echo anyway, so the prediction 4 stays.
#[test]
fn a_host_write_equal_to_the_carried_value_replaces_the_prediction() {
    let (host, client) = counter_pair(true, true);
    for posted in inc(&client) {
        let answer = run(&host, &posted.orbital, posted.leg.clone());
        fold(&client, &posted, &answer);
    }
    assert_eq!(number(&shown(&client, "Counter")["n"]), 3.0, "control: the host's clamp folded");
    let legs = inc(&client);
    assert_eq!(number(&shown(&client, "Counter")["n"]), 4.0, "the prediction");
    for posted in &legs {
        let answer = run(&host, &posted.orbital, posted.leg.clone());
        fold(&client, posted, &answer);
    }
    assert_eq!(number(&held(&host, "tab", "Counter").1["n"]), 3.0, "control: the host clamped again");
    assert_eq!(number(&shown(&client, "Counter")["n"]), 3.0, "no flight is open: the client shows the host's value");
}

/// `[shared]` `Doc`: `Editor` is `[client]` and never posts; `Saver` runs on the host. Both write `draft`.
fn shared_doc() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "v", "type": "string" }, { "name": "draft", "type": "string" }] },
            "traits": [
                { "name": "Editor", "linkedEntity": "Doc", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "editing", "isInitial": true }],
                    "transitions": [{ "from": "editing", "to": "editing", "event": "EDIT", "effects": [["set", "@entity.draft", "@payload.draft"]] }] } },
                { "name": "Saver", "linkedEntity": "Doc",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["set", "@entity.v", "@payload.v"]] },
                        { "from": "idle", "to": "idle", "event": "STAMP", "effects": [["set", "@entity.draft", "stamped"]] }] } }
            ]
        }]
    }))
}

fn shared_pair() -> (EmbeddedServer, EmbeddedKernel) {
    let host = EmbeddedServer::new(shared_doc()).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Main", "tab");
    (host, EmbeddedKernel::new(shared_doc(), "tab").unwrap())
}

fn edit(client: &EmbeddedKernel, draft: &str) {
    let wire = client.dispatch("Editor", None, "EDIT", from_json_value(&json!({ "draft": draft })).unwrap()).unwrap();
    assert!(legs_of(client, &wire).is_empty(), "a `[client]` write owes the host nothing");
}

/// The fold base's second hole: a host write to a new value overwrites a newer write of a `[client]` trait that never
/// posts, to the `[shared]` frame both write. Which write wins is the owner's ruling (K5 S10); until then the newer
/// client write must not be lost to an answer to an older leg.
#[test]
#[ignore = "G-CROSS-862: K5 S4 (prediction layers) with S10 (ownership of a [shared] field both a [client] and a server trait write, owner ruling)"]
fn a_host_answer_does_not_overwrite_a_newer_client_only_write_to_a_shared_frame() {
    let (host, client) = shared_pair();
    let wire = client.dispatch("Saver", None, "STAMP", Value::Null).unwrap();
    let posted = legs_of(&client, &wire);
    assert!(!posted.is_empty(), "STAMP is the host's");
    let answers: Vec<EventResponse> = posted.iter().map(|p| run(&host, &p.orbital, p.leg.clone())).collect();
    edit(&client, "mine");
    for (p, answer) in posted.iter().zip(&answers) {
        fold(&client, p, answer);
    }
    assert_eq!(shown(&client, "Editor")["draft"], json!("mine"), "the user's later edit is not lost to the older leg's answer");
}

/// G-CROSS-1017: `[shared]` `Doc`; `Editor` is `[client]` and sets `panel`; `Publisher` runs on the host, reads `panel`
/// into `v` and writes it back to "".
fn publishing() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "v", "type": "string" }, { "name": "panel", "type": "string" }] },
            "traits": [
                { "name": "Editor", "linkedEntity": "Doc", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "editing", "isInitial": true }],
                    "transitions": [{ "from": "editing", "to": "editing", "event": "OPEN", "effects": [
                        ["set", "@entity.panel", "@payload.panel"],
                        ["render-ui", "main", { "type": "guest-view", "program": "@entity.panel" }]] }] } },
                { "name": "Publisher", "linkedEntity": "Doc",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "CLOSE", "effects": [
                        ["set", "@entity.v", "@entity.panel"], ["set", "@entity.panel", ""],
                        ["render-ui", "side", { "type": "guest-view", "program": "@entity.panel" }]] },
                      { "from": "idle", "to": "idle", "event": "RESET", "effects": [
                        ["set", "@entity.panel", ""],
                        ["render-ui", "side", { "type": "guest-view", "program": "@entity.panel" }]] }] } }
            ]
        }]
    }))
}

/// The host closes the panel twice; between the two the client opens it on its own, or does not.
fn close_panel_twice(opened: Option<&str>) -> (EventResponse, EmbeddedServer, EmbeddedKernel) {
    let host = EmbeddedServer::new(publishing()).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Main", "tab");
    let client = EmbeddedKernel::new(publishing(), "tab").unwrap();
    let close = |client: &EmbeddedKernel| {
        let wire = client.dispatch("Publisher", None, "CLOSE", Value::Null).unwrap();
        let posted = legs_of(client, &wire);
        assert!(!posted.is_empty(), "CLOSE is the host's");
        let answers: Vec<EventResponse> = posted.iter().map(|p| run(&host, &p.orbital, p.leg.clone())).collect();
        for (p, answer) in posted.iter().zip(&answers) {
            fold(client, p, answer);
        }
        answers.into_iter().last().expect("one leg")
    };
    close(&client);
    if let Some(panel) = opened {
        let wire = client.dispatch("Editor", None, "OPEN", from_json_value(&json!({ "panel": panel })).unwrap()).unwrap();
        assert!(legs_of(&client, &wire).is_empty(), "a `[client]` write owes the host nothing");
        assert_eq!(shown(&client, "Editor")["panel"], json!(panel), "control: the client shows its own write");
    }
    let second = close(&client);
    (second, host, client)
}

/// The host's record already held "" when the client opened the panel on its own; the host's write of "" equals its
/// old copy and differs from the client's, so it is sent.
#[test]
fn a_host_write_equal_to_its_old_copy_but_not_the_clients_is_sent() {
    let (answer, host, client) = close_panel_twice(Some("publish"));
    assert_eq!(held(&host, "tab", "Publisher").1["v"], json!("publish"), "control: the leg carried the client's copy");
    assert_eq!(shown(&client, "Editor")["panel"], json!(""), "the client kept the panel it opened: {:?}", answer.frames);
}

/// Control: the client never changed the panel, so the host's write of "" is what the client holds and is not sent.
#[test]
fn a_host_write_equal_to_what_the_client_holds_is_not_sent_again() {
    let (answer, _host, _client) = close_panel_twice(None);
    let sent = serde_json::to_string(&answer.frames).unwrap();
    assert!(!sent.contains("panel"), "{sent}");
}

/// The host closes the panel, then resets it; the second leg carries the client's copy of `Publisher`'s frame, without `panel`
/// when `without_panel`. Answers the second close.
fn second_close_carrying(without_panel: bool) -> EventResponse {
    let host = EmbeddedServer::new(publishing()).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Main", "tab");
    let client = EmbeddedKernel::new(publishing(), "tab").unwrap();
    let mut answers = Vec::new();
    for event in ["CLOSE", "RESET"] {
        let wire = client.dispatch("Publisher", None, event, Value::Null).unwrap();
        for mut posted in legs_of(&client, &wire) {
            if !answers.is_empty() {
                let copy = if without_panel { json!({ "v": "" }) } else { json!({ "v": "", "panel": "" }) };
                posted.leg.entity_by_trait = Some(orbital_core_base::value::ValueMap::from_iter([(
                    "Publisher".into(),
                    from_json_value(&copy).unwrap(),
                )]));
            }
            let answer = run(&host, &posted.orbital, posted.leg.clone());
            fold(&client, &posted, &answer);
            answers.push(answer);
        }
    }
    answers.pop().expect("a second answer")
}

/// G-CROSS-1017: the client's carried copy lacks `panel`, which the record last sent as ""; the host writes "" again.
/// The client holds no `panel`, so the write is a difference and is sent (EXEC-DIST-7).
#[test]
fn a_host_write_of_a_field_the_clients_carried_copy_lacks_is_sent_even_when_equal_to_the_last_sent_value() {
    let answer = second_close_carrying(true);
    let sent = serde_json::to_string(&answer.frames).unwrap();
    assert!(sent.contains("panel"), "the client lacks `panel` and the host's write was not sent: {sent} WHOLE {}", serde_json::to_string(&answer).unwrap());
}

/// Control: the carried copy holds `panel` as "", so the same host write is not sent again.
#[test]
fn control_a_host_write_equal_to_the_value_the_carried_copy_holds_is_not_sent_again() {
    let answer = second_close_carrying(false);
    let sent = serde_json::to_string(&answer.frames).unwrap();
    assert!(!sent.contains("panel"), "{sent}");
}

/// Restore `Writer`'s frame in a client kernel; the response carries the diff against the frame it held.
fn restored(client: &EmbeddedKernel, entity: Json) -> EventResponse {
    client.restore(
        "Writer",
        None,
        orbital_core_runtime::kernel::TraitSnapshot { state: "idle".into(), entity: from_json_value(&entity).unwrap() },
    )
}

#[test]
fn a_field_the_previous_frame_held_and_the_next_does_not_is_carried_as_removed_so_the_clients_copy_drops_it() {
    let client = EmbeddedKernel::new(writer(), "tab").unwrap();
    let first = restored(&client, json!({ "id": "d", "v": "a", "w": "b" }));
    let second = restored(&client, json!({ "id": "d", "v": "a" }));
    let removed = delta(&second).ops.iter().any(|op| matches!(op, FrameOp::Del { .. }));
    assert!(removed, "the next frame lacks `w` and the diff names no removal: {:?}", delta(&second).ops);
    let both = folded(&[delta(&first), delta(&second)]);
    let frame = both.as_object().unwrap().values().next().expect("one frame").clone();
    assert_eq!(frame["v"], json!("a"), "control: the field both frames hold stays: {both}");
    assert!(frame.get("w").is_none(), "the client's copy kept the field the host dropped: {both}");
}

#[test]
fn control_a_frame_the_next_copy_holds_unchanged_produces_no_diff_entry() {
    let client = EmbeddedKernel::new(writer(), "tab").unwrap();
    restored(&client, json!({ "id": "d", "v": "a", "w": "b" }));
    let again = restored(&client, json!({ "id": "d", "v": "a", "w": "b" }));
    assert!(again.frames.is_none(), "an unchanged frame was sent again: {:?}", again.frames);
}

#[test]
fn control_a_host_write_of_an_unchanged_field_is_not_sent_again() {
    let host = EmbeddedServer::new(writer()).unwrap();
    crate::support::mount_session(&host, "Main", "tab");
    write(&host, "v", "a");
    let same = write(&host, "v", "a");
    assert!(same.frames.is_none(), "an unchanged field made a diff entry: {:?}", same.frames);
}

// ---------------------------------------------------------------------------------------------
// An inline embed that listens to a save is loaded again by it (G-CROSS-656)
// ---------------------------------------------------------------------------------------------

fn embedded_list() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "loads", "type": "string" }] },
            "traits": [
                { "name": "Saver", "linkedEntity": "Doc",
                  "emits": [{ "event": "SAVED", "scope": "external" }, { "event": "UNRELATED", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["emit", "SAVED", {}]] },
                        { "from": "idle", "to": "idle", "event": "POKE", "effects": [["emit", "UNRELATED", {}]] }] } },
                { "name": "InlineList", "linkedEntity": "Doc",
                  "listens": [{ "event": "SAVED", "triggers": "INIT", "source": { "kind": "trait", "trait": "Saver" } }],
                  "stateMachine": { "states": [{ "name": "browsing", "isInitial": true }],
                    "transitions": [{ "from": "browsing", "to": "browsing", "event": "INIT", "effects": [["set", "@entity.loads", "again"]] }] } }
            ]
        }]
    }))
}

fn ran_init(answer: &EventResponse) -> bool {
    answer
        .transitions
        .iter()
        .flatten()
        .any(|hop| hop.trait_name == "InlineList" && hop.event.as_deref() == Some("INIT"))
}

#[test]
fn an_inline_embed_that_listens_to_a_save_runs_its_load_again_when_the_save_is_emitted() {
    let host = EmbeddedServer::new(embedded_list()).unwrap();
    crate::support::mount_session(&host, "Main", "tab");
    let answer = run(&host, "Main", to("tab", "Saver", "SAVE", json!({})));
    assert!(ran_init(&answer), "the embed did not reload on the save: {:?}", answer.transitions);
}

#[test]
fn control_an_unrelated_emit_does_not_run_the_inline_embeds_load() {
    let host = EmbeddedServer::new(embedded_list()).unwrap();
    crate::support::mount_session(&host, "Main", "tab");
    let answer = run(&host, "Main", to("tab", "Saver", "POKE", json!({})));
    assert!(!ran_init(&answer), "an emit the embed does not listen to reloaded it: {:?}", answer.transitions);
}

// ---------------------------------------------------------------------------------------------
// Interleaving 2: a push sealed before a dispatch's answer, folded after it
// ---------------------------------------------------------------------------------------------

fn flow() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "step", "type": "string" }] },
            "traits": [{ "name": "Flow", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "running", "isInitial": true }, { "name": "awaitingApproval" }, { "name": "approved" }],
                    "transitions": [
                        { "from": "running", "to": "awaitingApproval", "event": "MODEL_DONE", "effects": [["set", "@entity.step", "awaiting"]] },
                        { "from": "awaitingApproval", "to": "approved", "event": "APPROVE", "effects": [["set", "@entity.step", "approved"]] }] } }]
        }]
    }))
}

/// The completion's push (`awaitingApproval`) is sealed first, the user's answer (`approved`) second, and the client
/// folds them the other way round: the frames are protected by their versions, the state today is not (the state loop
/// in `client_leg.rs` adopts `states` whether or not the delta was stale). The session is a protocol 2 client's: the
/// `state` op is sent to protocol 2 only.
#[test]
fn a_push_sealed_before_an_answer_but_folded_after_it_does_not_move_a_server_traits_state_back() {
    let host = EmbeddedServer::new(flow()).unwrap();
    mount_v2(&host, "Main", "tab");
    let client = EmbeddedKernel::new(flow(), "tab").unwrap();
    let push = run(&host, "Main", to("tab", "Flow", "MODEL_DONE", json!({})));
    let answer = run(&host, "Main", to("tab", "Flow", "APPROVE", json!({})));
    assert_eq!(held(&host, "tab", "Flow").0, "approved", "control: the host approved");
    fold_push(&client, &host, "Main", &answer);
    fold_push(&client, &host, "Main", &push);
    assert_eq!(shown(&client, "Flow")["step"], json!("approved"), "the frame is version-protected");
    assert_eq!(client.get_state("Flow", None), "approved", "the older push moved the state back");
}

// ---------------------------------------------------------------------------------------------
// Interleaving 4: a refused session remounts with its predicted frames and the retry lands twice
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "G-CROSS-862: the client half (K5 S4) carries the acknowledged 3; a restarted host admits the remount as a new session and runs INIT from defaults (`admit_request` trusts a carried copy only for a session it ended: `session_life.rs`), so it holds 1: owner ruling on a host trusting a client's copy of a session it never saw (EXEC-DIST-9)"]
fn a_remount_carries_the_acknowledged_frames_so_the_retried_write_lands_once() {
    let (host, client) = counter_pair(false, false);
    for _ in 0..3 {
        for posted in inc(&client) {
            let answer = run(&host, &posted.orbital, posted.leg.clone());
            fold(&client, &posted, &answer);
        }
    }
    assert_eq!(number(&shown(&client, "Counter")["n"]), 3.0, "control: three acknowledged INCs");
    let restarted = EmbeddedServer::new(counter(false, false)).unwrap();
    restarted.set_stateful(true);
    let legs = inc(&client);
    assert_eq!(number(&shown(&client, "Counter")["n"]), 4.0, "the prediction");
    for posted in &legs {
        let refused = match drive(&restarted, &posted.orbital, posted.leg.clone()) {
            Err(_) => true,
            Ok(answer) => !answer.success,
        };
        assert!(refused, "a restarted host does not know the session");
        let remount = client.reseed_leg(&[init("Counter")], None);
        let mounted = run(&restarted, "Main", remount);
        client.apply_server_response(&mounted, &HashSet::new()).unwrap();
        let retried = run(&restarted, &posted.orbital, posted.leg.clone());
        fold(&client, posted, &retried);
    }
    assert_eq!(number(&held(&restarted, "tab", "Counter").1["n"]), 4.0, "the predicted 4 was carried and the retry made 5");
    assert_eq!(number(&shown(&client, "Counter")["n"]), 4.0);
}

// ---------------------------------------------------------------------------------------------
// Trait states are layered with their frames (EXEC-DIST-3, EXEC-DIST-7a, EXEC-DIST-9)
// ---------------------------------------------------------------------------------------------

/// `Stepper` is optimistic and needs the host (a call); its NEXT emits MOVED, which moves the optimistic `Follower` in
/// the same cascade.
fn stepper() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0.0 }] },
            "traits": [
                { "name": "Stepper", "linkedEntity": "Tally", "dispatch": "optimistic",
                  "emits": [{ "event": "MOVED", "scope": "internal" }],
                  "stateMachine": { "states": [{ "name": "a", "isInitial": true }, { "name": "b" }, { "name": "c" }],
                    "transitions": [
                        { "from": "a", "to": "a", "event": "INIT" },
                        { "from": "a", "to": "b", "event": "NEXT", "effects": [
                            ["set", "@entity.n", ["+", "@entity.n", 1.0]], ["call-service", "svc", "op", {}], ["emit", "MOVED", {}]] },
                        { "from": "b", "to": "c", "event": "NEXT", "effects": [
                            ["set", "@entity.n", ["+", "@entity.n", 1.0]], ["call-service", "svc", "op", {}], ["emit", "MOVED", {}]] }] } },
                { "name": "Follower", "linkedEntity": "Tally", "dispatch": "optimistic",
                  "listens": [{ "event": "MOVED", "triggers": "FOLLOW", "source": { "kind": "trait", "trait": "Stepper" } }],
                  "stateMachine": { "states": [{ "name": "x", "isInitial": true }, { "name": "y" }, { "name": "z" }],
                    "transitions": [
                        { "from": "x", "to": "x", "event": "INIT" },
                        { "from": "x", "to": "y", "event": "FOLLOW" },
                        { "from": "y", "to": "z", "event": "FOLLOW" }] } }
            ]
        }]
    }))
}

/// A stateful host and a mounted client; the session's live stream is open, so closing it ends the session.
fn stepper_pair() -> (EmbeddedServer, EmbeddedKernel, u64) {
    let host = EmbeddedServer::new(stepper()).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Main", "tab");
    let stream = host.open_session_stream("tab");
    let client = EmbeddedKernel::new(stepper(), "tab").unwrap();
    mount_client(&host, &client, &["Stepper", "Follower"]);
    (host, client, stream)
}

fn next(client: &EmbeddedKernel) -> (u64, Vec<Posted>) {
    let wire = client.dispatch("Stepper", None, "NEXT", Value::Null).unwrap();
    let flight = wire.flight.expect("NEXT owes the host its call");
    (flight, legs_of(client, &wire))
}

fn states(client: &EmbeddedKernel) -> (String, String) {
    (client.get_state("Stepper", None), client.get_state("Follower", None))
}

fn answer_all(host: &EmbeddedServer, client: &EmbeddedKernel, legs: &[Posted]) {
    for posted in legs {
        let answer = run(host, &posted.orbital, posted.leg.clone());
        fold(client, posted, &answer);
    }
}

#[test]
fn a_refused_optimistic_leg_returns_every_trait_its_cascade_moved_to_its_confirmed_state() {
    let (_host, client, _) = stepper_pair();
    let (flight, _) = next(&client);
    assert_eq!(states(&client), ("b".to_string(), "y".to_string()), "control: the prediction moved both traits");
    client.end_flight(flight);
    assert_eq!(states(&client), ("a".to_string(), "x".to_string()), "the refusal drops the whole layer, the listener's state too");
}

/// Only an optimistic dispatch rolls back (EXEC-DIST-3): a server trait's flight that ends unanswered (a host that
/// carries the circuit state is never posted its stateful leg) keeps what the client ran.
#[test]
fn a_non_optimistic_flight_ending_unanswered_keeps_the_state_it_moved() {
    let client = EmbeddedKernel::new(flow(), "tab").unwrap();
    let wire = client.dispatch("Flow", None, "MODEL_DONE", Value::Null).unwrap();
    let flight = wire.flight.expect("a server trait's step owes a stateful leg");
    client.end_flight(flight);
    assert_eq!(client.get_state("Flow", None), "awaitingApproval");
    assert_eq!(shown(&client, "Flow")["step"], json!("awaiting"), "its frame write stands too");
}

#[test]
fn control_an_answered_optimistic_leg_keeps_the_states_its_cascade_moved() {
    let (host, client, _) = stepper_pair();
    let (flight, legs) = next(&client);
    answer_all(&host, &client, &legs);
    client.end_flight(flight);
    assert_eq!(held(&host, "tab", "Stepper").0, "b");
    assert_eq!(states(&client), ("b".to_string(), "y".to_string()));
}

#[test]
fn a_refused_leg_returns_to_the_states_an_earlier_answer_acknowledged() {
    let (host, client, _) = stepper_pair();
    let (first, legs) = next(&client);
    answer_all(&host, &client, &legs);
    client.end_flight(first);
    let (second, _) = next(&client);
    assert_eq!(states(&client), ("c".to_string(), "z".to_string()), "control: the second prediction");
    client.end_flight(second);
    assert_eq!(states(&client), ("b".to_string(), "y".to_string()), "the acknowledged states, not the first prediction's base");
}

/// The host ended the session; the client remounts it from what it acknowledged (EXEC-DIST-19) and retries the refused
/// leg once. A remount carrying the predicted `b` would make the retried NEXT run from `b` to `c`.
#[test]
fn a_remount_after_a_refused_session_carries_the_confirmed_states_and_the_retried_step_runs_once() {
    let (host, client, stream) = stepper_pair();
    let (flight, legs) = next(&client);
    assert!(host.close_session_stream(stream), "control: the host frees the session");
    for posted in &legs {
        let refusal = drive(&host, &posted.orbital, posted.leg.clone()).expect_err("an ended session refuses the leg");
        assert!(refusal.starts_with("SESSION_ENDED"), "{refusal}");
        let remount = client.reseed_leg(&[init("Stepper"), init("Follower")], None);
        let carried: Vec<(String, String)> = remount.traits.iter().flatten().map(|t| (t.r#trait.clone(), t.from.clone())).collect();
        assert_eq!(
            carried,
            vec![("Stepper".to_string(), "a".to_string()), ("Follower".to_string(), "x".to_string())],
            "the remount carries the acknowledged states, never the prediction"
        );
        let mounted = run(&host, "Main", remount);
        client.apply_server_response_since(&mounted, &HashSet::new(), None).unwrap();
        let retried = run(&host, &posted.orbital, posted.leg.clone());
        fold(&client, posted, &retried);
    }
    client.end_flight(flight);
    assert_eq!(held(&host, "tab", "Stepper").0, "b", "the retried NEXT ran once, from the carried `a`");
    assert_eq!(held(&host, "tab", "Follower").0, "y");
    assert_eq!(number(&held(&host, "tab", "Stepper").1["n"]), 1.0);
    assert_eq!(states(&client), ("b".to_string(), "y".to_string()));
}

// ---------------------------------------------------------------------------------------------
// Interleaving 5: a delta of a previous server incarnation whose `from` matches the new record
// ---------------------------------------------------------------------------------------------

#[test]
fn a_delta_of_a_previous_incarnation_is_not_applied_to_the_new_one() {
    let old = EmbeddedServer::new(writer()).unwrap();
    old.kernel().set_frames_boot(1);
    mount_v2(&old, "Main", "tab");
    let client = EmbeddedKernel::new(writer(), "tab").unwrap();
    fold_push(&client, &old, "Main", &write(&old, "v", "one"));
    let late = write(&old, "v", "two");
    assert_eq!((delta(&late).from, delta(&late).to), (1, 2));
    let restarted = EmbeddedServer::new(writer()).unwrap();
    restarted.kernel().set_frames_boot(2);
    mount_v2(&restarted, "Main", "tab");
    let fresh = write(&restarted, "w", "x");
    assert!(delta(&fresh).is_snapshot() && delta(&fresh).to == 1, "{:?}", fresh.frames);
    fold_push(&client, &restarted, "Main", &fresh);
    assert_eq!(shown(&client, "Writer")["w"], json!("x"));
    client.apply_server_response(&late, &HashSet::new()).unwrap();
    assert_ne!(shown(&client, "Writer")["v"], json!("two"), "the old process's delta landed on the new record's version 1");
}

// ---------------------------------------------------------------------------------------------
// Interleaving 7: a snapshot clears fields only the client wrote on a frame bound to client and server traits
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "G-CROSS-862: K5 S10 (ownership of a [shared] field both a [client] and a server trait write, owner ruling): `Saver`'s STAMP also sets `draft`, so the field is the host's and its snapshot clears it"]
fn a_snapshot_keeps_the_fields_only_the_client_wrote_on_a_shared_frame() {
    let (host, client) = shared_pair();
    let save = |v: &str| run(&host, "Main", to("tab", "Saver", "SAVE", json!({ "v": v })));
    fold_push(&client, &host, "Main", &save("a"));
    edit(&client, "mine");
    assert_eq!(shown(&client, "Editor")["draft"], json!("mine"));
    for n in 0..70 {
        save(&format!("lost{n}"));
    }
    let last = save("c");
    fold_push(&client, &host, "Main", &last);
    assert_eq!(shown(&client, "Saver")["v"], json!("c"), "control: the client caught up through a snapshot");
    assert_eq!(shown(&client, "Editor")["draft"], json!("mine"), "the snapshot's clear dropped the client's own field");
}

// ---------------------------------------------------------------------------------------------
// Interleaving 8 seen from the client
// ---------------------------------------------------------------------------------------------

#[test]
fn a_client_folding_a_parked_dispatchs_late_seal_shows_what_the_host_holds() {
    let host = EmbeddedServer::new(parked_writer()).unwrap();
    crate::support::mount_session(&host, "Main", "tab");
    let client = EmbeddedKernel::new(parked_writer(), "tab").unwrap();
    let (flight, requests) = match host.start("Main", to("tab", "Writer", "GO", json!({}))).unwrap() {
        ServerProgress::Await { flight, requests } => (flight, requests),
        _ => panic!("GO parks on its keyed call"),
    };
    let set = run(&host, "Main", to("tab", "Writer", "SET", json!({})));
    fold_push(&client, &host, "Main", &set);
    let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
    let ServerProgress::Done(go) = host.resume(flight, replies).unwrap() else { panic!("GO ends") };
    fold_push(&client, &host, "Main", &go);
    assert_eq!(number(&shown(&client, "Writer")["x"]), number(&held(&host, "tab", "Writer").1["x"]));
}

// ---------------------------------------------------------------------------------------------
// A `[client]` write with no flight is the client's at once (`orbital-wasm` held-program repeat)
// ---------------------------------------------------------------------------------------------

/// `wasm_api_session`'s viewer, in core: `[shared]` `Arena`, the `[client]` `Viewer` sets `program` on LOAD and only
/// renders it on SHOW.
fn viewer(program_field: Json) -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Arena", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "score", "type": "number", "default": 0.0 }, program_field] },
            "traits": [{ "name": "Viewer", "linkedEntity": "Arena", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "showing", "isInitial": true }],
                    "transitions": [
                        { "from": "showing", "to": "showing", "event": "LOAD", "effects": [
                            ["set", "@entity.program", "@payload.program"],
                            ["render-ui", "main", { "type": "guest-view", "program": "@entity.program" }]] },
                        { "from": "showing", "to": "showing", "event": "SHOW", "effects": [
                            ["render-ui", "main", { "type": "guest-view", "program": "@entity.program" }]] }] } }]
        }]
    }))
}

fn rendered(wire: &DispatchWire) -> Json {
    let response = serde_json::to_value(&wire.response).unwrap();
    let render = response["clientEffectsByTrait"]
        .as_array()
        .and_then(|paints| paints.iter().find(|p| p["traitName"] == json!("Viewer") && p["effect"][0] == json!("render-ui")))
        .cloned()
        .unwrap_or_else(|| panic!("a Viewer render: {response}"));
    render["effect"][2]["program"].clone()
}

fn load_then_show(program_field: Json, value: Json) {
    let client = EmbeddedKernel::new(viewer(program_field), "c").unwrap();
    let load = client.dispatch("Viewer", None, "LOAD", from_json_value(&json!({ "program": value })).unwrap()).unwrap();
    assert!(load.flight.is_none(), "control: a `[client]` step that owes nothing opens no flight");
    assert_eq!(rendered(&load), value, "control: LOAD renders what it set");
    assert_eq!(shown(&client, "Viewer")["program"], value, "the frame holds what LOAD set");
    let show = client.dispatch("Viewer", None, "SHOW", Value::Null).unwrap();
    assert_eq!(rendered(&show), value, "the next dispatch reads what LOAD set");
}

#[test]
fn a_client_traits_record_write_is_read_by_its_next_dispatch() {
    load_then_show(
        json!({ "name": "program", "type": "object", "nullable": true, "properties": {
            "name": { "type": "string" }, "traits": { "type": "array", "items": { "type": "object", "properties": { "name": { "type": "string" } } } } } }),
        json!({ "name": "crm", "traits": [{ "name": "Deals" }, { "name": "Contacts" }] }),
    );
}

#[test]
fn control_a_client_traits_number_write_is_read_by_its_next_dispatch() {
    load_then_show(json!({ "name": "program", "type": "number", "nullable": true }), json!(7.0));
}

// ---------------------------------------------------------------------------------------------
// A host never trusts a client's copy of a session it never saw (EXEC-DIST-9, owner 2026-12-07, G-CROSS-862)
// ---------------------------------------------------------------------------------------------

#[test]
fn a_restarted_host_runs_a_remounts_init_from_defaults_and_never_trusts_the_clients_copy() {
    let mut world = World::new();
    for _ in 0..3 {
        world.tick();
    }
    while let Some(message) = world.network.pop() {
        world.deliver(message);
    }
    assert_eq!(number(&shown(&world.client, "Log")["seq"]), 3.0, "control: the client holds the host's three ticks");
    let carried = world.client.reseed_leg(&[init("Log"), init("Counter")], None);
    let kept = run(&world.host, "Main", carried.clone());
    assert_eq!(sent_seq(&kept), Some(0.0), "EXEC-SEED-8: a mount starts the host's copy from the top, even on a host that kept the session");
    assert_eq!(held(&world.host, "tab", "Log").0, "even");
    world.restart();
    assert!(drive(&world.host, "Main", to("tab", "Log", "TICK", json!({}))).is_err(), "a restarted host never saw the session");
    let fresh = run(&world.host, "Main", carried);
    assert_eq!(sent_seq(&fresh), Some(0.0), "the client's copy was not trusted: INIT ran from defaults");
    assert_eq!(held(&world.host, "tab", "Log").0, "even");
}

// ---------------------------------------------------------------------------------------------
// The property test: random interleavings against the four invariants
// ---------------------------------------------------------------------------------------------

/// A seeded xorshift64: no dependency, the same run for the same seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// `Log` is the host's (each TICK bumps `seq` and flips its state); `Counter` is optimistic with a host call.
fn sync_program() -> OrbitalSchema {
    program(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Line", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "seq", "type": "number", "default": 0.0 }] },
            "auxiliaryEntities": [{ "name": "Tally", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0.0 }] }],
            "traits": [
                { "name": "Log", "linkedEntity": "Line",
                  "stateMachine": { "states": [{ "name": "even", "isInitial": true }, { "name": "odd" }],
                    "transitions": [
                        { "from": "even", "to": "even", "event": "INIT" },
                        { "from": "odd", "to": "odd", "event": "INIT" },
                        { "from": "even", "to": "odd", "event": "TICK", "effects": [["set", "@entity.seq", ["+", "@entity.seq", 1.0]]] },
                        { "from": "odd", "to": "even", "event": "TICK", "effects": [["set", "@entity.seq", ["+", "@entity.seq", 1.0]]] }] } },
                { "name": "Counter", "linkedEntity": "Tally", "dispatch": "optimistic",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [
                        { "from": "ready", "to": "ready", "event": "INIT" },
                        { "from": "ready", "to": "ready", "event": "INC", "effects": [["set", "@entity.n", ["+", "@entity.n", 1.0]], ["call-service", "svc", "op", {}]] }] } }
            ]
        }]
    }))
}

/// A message on its way to the client: a push, or the answer to a posted leg.
enum Message {
    Push(EventResponse),
    Answer(Posted, EventResponse),
}

struct World {
    host: EmbeddedServer,
    client: EmbeddedKernel,
    network: Vec<Message>,
    delivered: Vec<EventResponse>,
    seen_seq: f64,
    restarted: bool,
}

impl World {
    fn new() -> Self {
        let host = EmbeddedServer::new(sync_program()).unwrap();
        host.set_stateful(true);
        host.kernel().set_frames_boot(1);
        mount_v2(&host, "Main", "tab");
        let client = EmbeddedKernel::new(sync_program(), "tab").unwrap();
        mount_client(&host, &client, &["Log", "Counter"]);
        Self { host, client, network: Vec::new(), delivered: Vec::new(), seen_seq: 0.0, restarted: false }
    }

    /// Post `posted` as the web host does: a refused leg remounts the session from the client's copy and is retried once.
    fn post(&mut self, posted: Posted) {
        let answer = match drive(&self.host, &posted.orbital, posted.leg.clone()) {
            Ok(answer) if answer.success => answer,
            _ => {
                self.remount();
                run(&self.host, &posted.orbital, posted.leg.clone())
            }
        };
        self.network.push(Message::Answer(posted, answer));
    }

    fn tick(&mut self) {
        if let Ok(push) = drive(&self.host, "Main", to("tab", "Log", "TICK", json!({}))) {
            self.network.push(Message::Push(push));
        }
    }

    fn predict(&mut self) {
        for posted in inc(&self.client) {
            self.post(posted);
        }
    }

    fn deliver(&mut self, message: Message) {
        let (applied, response) = match &message {
            Message::Push(push) => (self.client.apply_server_response_since(push, &HashSet::new(), None).unwrap(), push.clone()),
            Message::Answer(posted, answer) => {
                let applied = self.client.apply_server_response_since(answer, &posted.delivered, posted.flight).unwrap();
                if let Some(flight) = posted.flight {
                    self.client.end_flight(flight);
                }
                (applied, answer.clone())
            }
        };
        if let Some(resync) = applied.resync.or_else(|| self.client.frames_resync()) {
            let asked = EventRequest { client_id: Some(resync.session.clone()), frames_since: Some(resync.since), frames_protocol: 2, ..Default::default() };
            if let Ok(snapshot) = drive(&self.host, "Main", asked) {
                self.client.apply_server_response_since(&snapshot, &HashSet::new(), None).unwrap();
            }
        }
        self.delivered.push(response);
    }

    /// A message lost on the way: a lost answer's flight is given up on, as a host gives up on a leg that never answers.
    fn lose(&mut self, at: usize) {
        if let Message::Answer(Posted { flight: Some(flight), .. }, _) = self.network.remove(at) {
            self.client.end_flight(flight);
        }
    }

    /// The client's next contact with a host that lost its session remounts it from the client's copy (EXEC-DIST-9).
    fn remount(&mut self) {
        let mut remount = self.client.reseed_leg(&[init("Log"), init("Counter")], None);
        remount.frames_protocol = 2;
        let mounted = run(&self.host, "Main", remount);
        self.network.push(Message::Push(mounted));
    }

    fn restart(&mut self) {
        let host = EmbeddedServer::new(sync_program()).unwrap();
        host.set_stateful(true);
        host.kernel().set_frames_boot(2);
        self.host = host;
        self.restarted = true;
    }

    /// Invariant 3: no value of a lower version replaces one of a higher: the host's `seq` only grows, so the client's
    /// never shrinks.
    /// A restarted host never trusts the remount's copy of a session it never saw (EXEC-DIST-9, owner 2026-12-07), so its
    /// `seq` starts again from the defaults: the monotonic check holds for the host that kept the session.
    fn check_monotonic(&mut self, seed: u64, step: usize) {
        if self.restarted {
            return;
        }
        let seq = shown(&self.client, "Log")["seq"].as_f64().unwrap_or(0.0);
        assert!(seq >= self.seen_seq, "seed {seed} step {step}: the client's seq went back from {} to {seq}", self.seen_seq);
        self.seen_seq = seq;
    }

    /// Invariants 1, 2 and 4 once nothing is in flight: the client shows what the host holds, every write it
    /// acknowledged included, and its predictions are gone.
    fn check_settled(&mut self, seed: u64) {
        if drive(&self.host, "Main", to("tab", "Log", "TICK", json!({}))).is_err() {
            self.remount();
        }
        self.tick();
        while let Some(message) = self.network.pop() {
            self.deliver(message);
        }
        let (state, line) = held(&self.host, "tab", "Log");
        assert_eq!(shown(&self.client, "Log")["seq"], line["seq"], "seed {seed}: the confirmed seq is the host's");
        assert_eq!(self.client.get_state("Log", None), state, "seed {seed}: the confirmed state is the host's");
        // A host that restarted and never ran INC holds no `n`: the field's declared default, 0, is what the client shows.
        let host_n = held(&self.host, "tab", "Counter").1["n"].as_f64().unwrap_or(0.0);
        assert_eq!(number(&shown(&self.client, "Counter")["n"]), host_n, "seed {seed}: visible equals confirmed once no flight is open");
    }
}

#[test]
fn random_interleavings_keep_the_four_frame_invariants() {
    for seed in 1..=48u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut world = World::new();
        let mut restarted = false;
        for step in 0..40 {
            match rng.below(10) {
                0..=2 => world.tick(),
                3 | 4 => world.predict(),
                5..=7 if !world.network.is_empty() => {
                    let at = rng.below(world.network.len());
                    let message = world.network.remove(at);
                    world.deliver(message);
                }
                8 if !world.delivered.is_empty() => {
                    let again = world.delivered[rng.below(world.delivered.len())].clone();
                    world.deliver(Message::Push(again));
                }
                9 if !world.network.is_empty() && rng.below(3) == 0 => {
                    let at = rng.below(world.network.len());
                    world.lose(at);
                }
                9 if !restarted && rng.below(4) == 0 => {
                    world.restart();
                    restarted = true;
                }
                _ => {}
            }
            world.check_monotonic(seed, step);
        }
        world.check_settled(seed);
    }
}
