//! EXEC-SEED-2 / EXEC-DIST-9: a session's mount is its own. Sessions on one session kernel, or on one kernel a host
//! drives in place, each hold and release their own deliveries: a client's mount posts its legs one request at a time,
//! so another viewer's request lands between them, and it never moves what this viewer's traits receive. A session's
//! end drops what its mount held.
use crate::support::served::served_with;
use crate::support::{mount_session, TestKernel};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// `Seeder`'s `INIT` emits `SEED`, which `Body` hears as `SET`; `Body` is `ready` only after its own `INIT`.
fn level() -> serde_json::Value {
    json!({ "name": "Boot", "typeContractVersion": 1, "orbitals": [{
        "name": "Level",
        "entity": { "name": "World", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Seeder", "linkedEntity": "World",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "SEED", { "v": 1 }]] },
                  { "from": "idle", "to": "idle", "event": "PING" }] } },
            { "name": "Body", "linkedEntity": "World",
              "listens": [{ "event": "SEED", "triggers": "SET", "source": { "kind": "trait", "trait": "Seeder" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }, { "name": "seeded" }], "transitions": [
                  { "from": "idle", "to": "ready", "event": "INIT" },
                  { "from": "ready", "to": "seeded", "event": "SET" }] } }],
        "pages": [] }] })
}

fn schema() -> OrbitalSchema {
    from_json_value(&level()).unwrap()
}

/// A client's leg carrying its mount: the traits it still awaits.
fn leg(awaiting: &[&str]) -> Value {
    from_json_value(&json!({ "_awaitingInit": awaiting })).unwrap()
}

type Outcomes = Vec<(String, orbital_core_runtime::process_result::ProcessEventResult)>;

/// `session`'s leg: `trait_name` steps `event` with the client's mount `awaiting`.
fn post(kernel: &RuntimeKernel, session: &str, trait_name: &str, event: &str, awaiting: &[&str]) -> Outcomes {
    let turn = kernel.host_turn(Some(session));
    crate::support::door::run(&turn, trait_name, None, event, leg(awaiting)).unwrap()
}

fn sets(outcomes: &Outcomes) -> usize {
    outcomes.iter().filter(|(name, r)| name == "Body" && r.executed && r.event.as_deref() == Some("SET")).count()
}

fn body_in(kernel: &RuntimeKernel, session: &str) -> String {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("Body", None).map_or_else(|| "idle".to_string(), |state| state.current_state)
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

fn held(kernel: &RuntimeKernel) -> (u64, u64) {
    (table(kernel, "mountHeld"), table(kernel, "mountAwaiting"))
}

/// A session other than `of` whose dispatches run on `of`'s session kernel.
fn neighbour_of(kernel: &RuntimeKernel, of: &str) -> String {
    let place = kernel.place_of_viewer(of).expect("a served program has session places");
    (0..512).map(|i| format!("b{i}")).find(|b| kernel.place_of_viewer(b) == Some(place)).expect("a session on the same kernel")
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Both sessions hold a `SEED` for their own `Body`; each `Body`'s `INIT` receives its own session's, once.
fn each_session_releases_only_its_own(kernel: &RuntimeKernel, a: &str, b: &str) {
    post(kernel, a, "Seeder", "INIT", &["Body"]);
    post(kernel, b, "Seeder", "INIT", &["Body"]);
    assert_eq!((body_in(kernel, a), body_in(kernel, b)), ("idle".to_string(), "idle".to_string()), "both SEEDs are held");
    let a_init = post(kernel, a, "Body", "INIT", &[]);
    assert_eq!(sets(&a_init), 1, "{a}'s Body heard its own SEED once: {a_init:?}");
    assert_eq!(body_in(kernel, a), "seeded");
    assert_eq!(body_in(kernel, b), "idle", "{b}'s Body was touched by {a}'s INIT");
    let b_init = post(kernel, b, "Body", "INIT", &[]);
    assert_eq!(sets(&b_init), 1, "{b}'s SEED was released into {a}'s dispatch instead of being held for {b}'s Body: {b_init:?}");
    assert_eq!(body_in(kernel, b), "seeded");
}

/// While `a`'s mount is in flight (a `SEED` held for its `Body`), `b` posts its own mount, which awaits nothing: `a`'s
/// held `SEED` stays held and reaches `a`'s `Body` after its `INIT`, once.
fn another_sessions_mount_leaves_a_held_delivery_held(kernel: &RuntimeKernel, a: &str, b: &str) {
    post(kernel, a, "Seeder", "INIT", &["Body"]);
    let b_ping = post(kernel, b, "Seeder", "PING", &[]);
    assert_eq!(sets(&b_ping), 0, "{a}'s held SEED was released into {b}'s dispatch: {b_ping:?}");
    assert_eq!(body_in(kernel, b), "idle");
    assert_eq!(body_in(kernel, a), "idle", "{a}'s SEED is still held for its Body's INIT");
    let a_init = post(kernel, a, "Body", "INIT", &[]);
    assert_eq!(sets(&a_init), 1, "{a}'s held SEED was lost when {b} posted its mount: {a_init:?}");
    assert_eq!(body_in(kernel, a), "seeded");
}

#[test]
fn two_sessions_on_one_session_kernel_each_release_only_their_own_held_delivery() {
    let kernel = served_with(schema());
    let b = neighbour_of(&kernel, "tab-a");
    each_session_releases_only_its_own(&kernel, "tab-a", &b);
}

#[test]
fn a_mount_posted_by_another_session_on_the_same_session_kernel_leaves_a_held_delivery_held() {
    let kernel = served_with(schema());
    let b = neighbour_of(&kernel, "tab-a");
    another_sessions_mount_leaves_a_held_delivery_held(&kernel, "tab-a", &b);
}

#[test]
fn two_sessions_on_an_unserved_kernel_each_release_only_their_own_held_delivery() {
    let kernel = TestKernel::server().build(level());
    each_session_releases_only_its_own(&kernel, "tab-a", "tab-b");
}

#[test]
fn a_mount_posted_by_another_session_on_an_unserved_kernel_leaves_a_held_delivery_held() {
    let kernel = TestKernel::server().build(level());
    another_sessions_mount_leaves_a_held_delivery_held(&kernel, "tab-a", "tab-b");
}

fn request(client: &str, trait_name: &str, event: &str, awaiting: &[&str]) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some(trait_name.to_string()),
        client_id: Some(client.to_string()),
        payload: Some(leg(awaiting)),
        ..Default::default()
    }
}

fn start(server: &EmbeddedServer, client: &str, trait_name: &str, event: &str, awaiting: &[&str]) {
    match server.start("Level", request(client, trait_name, event, awaiting)).expect("the leg is admitted") {
        ServerProgress::Done(response) => assert!(response.success, "{client}'s {trait_name} {event} failed: {response:?}"),
        _ => panic!("{client}'s {trait_name} {event} asked the host for something"),
    }
}

// The embedded server a JS host drives in place: two clients' legs interleaved by the host.
#[test]
fn two_clients_legs_interleaved_on_the_embedded_server_each_reach_their_own_body() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Level", "tab-a");
    mount_session(&server, "Level", "tab-b");
    start(&server, "tab-a", "Seeder", "INIT", &["Body"]);
    start(&server, "tab-b", "Seeder", "PING", &[]);
    start(&server, "tab-b", "Seeder", "INIT", &["Body"]);
    start(&server, "tab-a", "Body", "INIT", &[]);
    assert_eq!(body_in(server.kernel(), "tab-a"), "seeded", "tab-a's SEED was lost or released into tab-b's leg");
    assert_eq!(body_in(server.kernel(), "tab-b"), "idle", "tab-b's SEED reached its Body before its INIT");
    start(&server, "tab-b", "Body", "INIT", &[]);
    assert_eq!(body_in(server.kernel(), "tab-b"), "seeded", "tab-b's SEED was released into tab-a's leg");
}

// Control: one session alone holds the delivery, then delivers it once right after its receiver's INIT.
#[test]
fn control_one_session_alone_holds_then_delivers_once_after_the_receivers_init() {
    let kernel = served_with(schema());
    post(&kernel, "tab-a", "Seeder", "INIT", &["Body"]);
    assert_eq!(body_in(&kernel, "tab-a"), "idle");
    let init = post(&kernel, "tab-a", "Body", "INIT", &[]);
    assert_eq!(sets(&init), 1, "{init:?}");
    assert_eq!(body_in(&kernel, "tab-a"), "seeded");
    assert_eq!(held(&kernel), (0, 0), "nothing stays held once delivered");
}

// Control: a kernel with no viewer (the program session: a boot mount, a client-role kernel) holds as before.
#[test]
fn control_the_program_session_holds_then_delivers_as_before() {
    let kernel = TestKernel::server().build(level());
    kernel.program_turn().mount_traits(["Seeder", "Body"]);
    crate::support::door::run(&kernel.program_turn(), "Seeder", None, "INIT", Value::Null).unwrap();
    assert_eq!(kernel.program_turn().get_state("Body", None).map(|s| s.current_state), None, "held, not delivered before Body's INIT");
    assert_eq!(held(&kernel), (1, 1));
    let init = crate::support::door::run(&kernel.program_turn(), "Body", None, "INIT", Value::Null).unwrap();
    assert_eq!(sets(&init), 1);
    assert_eq!(held(&kernel), (0, 0));
}

/// `Picker` (`[client]`) asks from its `INIT`; `Asker` (server) answers with a persist.
fn held_client_ask() -> serde_json::Value {
    json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Picker", "dispatch": "client",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }],
                  "transitions": [{ "from": "idle", "to": "asking", "event": "INIT", "effects": [["emit", "ASK", {}]] }] } },
            { "name": "Asker", "linkedEntity": "Note",
              "listens": [{ "event": "ASK", "triggers": "ASKED", "source": { "kind": "trait", "trait": "Picker" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "INIT", "effects": [["persist", "create", "Note", {}]] },
                  { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["persist", "create", "Note", {}]] }] } }] }] })
}

// Control: a client-role kernel posts the server listener of a `[client]` step's emit as its own leg at once, and the
// server seed's INIT as its own leg: the browser holds nothing back for the listener's lifecycle.
#[test]
fn control_a_client_role_kernel_posts_a_client_emits_server_listener_and_the_server_seed_each_as_one_leg() {
    let kernel = TestKernel::client().build(held_client_ask());
    kernel.program_turn().mount_traits(["Picker", "Asker"]);
    let picker = kernel.program_turn().dispatch_with_server_leg("App", "Picker", None, "INIT", Value::Null, Some("tab-1")).unwrap();
    let posted: Vec<(&str, Option<&str>)> = picker.server_legs.iter().map(|l| (l.event.as_str(), l.target_trait.as_deref())).collect();
    assert_eq!(posted, vec![("ASKED", Some("Asker"))], "the listener is posted by the client step");
    let asker = kernel.program_turn().dispatch_with_server_leg("App", "Asker", None, "INIT", Value::Null, Some("tab-1")).unwrap();
    let events: Vec<&str> = asker.server_legs.iter().map(|l| l.event.as_str()).collect();
    assert_eq!(events, vec!["INIT"], "the seed's own leg only; the ask was posted once already");
}

// A session that ends with a delivery held leaves nothing of its mount; the other session's mount is untouched.
#[test]
fn a_session_ending_with_a_delivery_held_leaves_nothing_of_its_mount() {
    let kernel = served_with(schema());
    let b = neighbour_of(&kernel, "tab-a");
    post(&kernel, "tab-a", "Seeder", "INIT", &["Body"]);
    post(&kernel, &b, "Seeder", "INIT", &["Body"]);
    assert_eq!(held(&kernel), (2, 2), "each session holds its own SEED for its own Body");
    kernel.free_session("tab-a");
    until("tab-a's end ran", || !kernel.owner_work_in_flight() && kernel.session_ended("tab-a") && held(&kernel) == (1, 1));
    let init = post(&kernel, &b, "Body", "INIT", &[]);
    assert_eq!(sets(&init), 1, "{b}'s held SEED did not outlive tab-a's end: {init:?}");
    assert_eq!(held(&kernel), (0, 0));
}

#[test]
fn a_session_ending_in_place_with_a_delivery_held_leaves_nothing_of_its_mount() {
    let kernel = TestKernel::server().build(level());
    post(&kernel, "tab-a", "Seeder", "INIT", &["Body"]);
    assert_eq!(held(&kernel), (1, 1));
    kernel.free_session("tab-a");
    assert!(kernel.session_ended("tab-a"));
    assert_eq!(held(&kernel), (0, 0), "the ended session's mount outlived it");
}
