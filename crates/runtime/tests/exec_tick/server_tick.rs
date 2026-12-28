// A server tick is a resumable dispatch (`EventRequest.run_tick`): the host owns the timer, the kernel owns which
// tick fires — its trait's mount scope, `appliesTo`, the rows it runs over. JS twins:
// `almadar-runtime/test/{tick-mount-scope,tick-applies-to-states,pause-ticks}.test.ts`.

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::{json, Value as Json};
use std::sync::Arc;
use {orbital_core_base::bus_event::tick_event_key, orbital_core_runtime::effects::RunTick};
use {
    orbital_core_base::schema::types::OrbitalSchema,
    orbital_core_base::value::Value,
    orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed},
};
use orbital_core_base::bus_event::UNMOUNT_EVENT;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_runtime::config::{KernelConfig, ProgramHalves};

#[path = "../support/mod.rs"]
mod support;

fn trait_with_tick(name: &str, emit: &str, background: bool, applies_to: Option<Json>) -> Json {
    let mut tick = json!({ "name": "beat", "interval": 10, "effects": [["emit", emit, {}]] });
    if background {
        tick["runsInBackground"] = json!(true);
    }
    if let Some(applies_to) = applies_to {
        tick["appliesTo"] = applies_to;
    }
    json!({
        "name": name, "linkedEntity": "Cell",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }],
            "events": [{ "key": "START", "name": "START" }],
            "transitions": [{ "from": "idle", "to": "running", "event": "START" }]
        },
        "ticks": [tick],
        "emits": [{ "event": emit }]
    })
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                trait_with_tick("Scoped", "SCOPED_PULSE", false, None),
                trait_with_tick("Background", "BG_PULSE", true, None),
                trait_with_tick("InRunning", "RUNNING_PULSE", true, Some(json!(["running"]))),
                trait_with_tick("EmptyList", "EMPTY_PULSE", true, Some(json!([]))),
            ]
        }]
    }))
    .unwrap()
}

/// `Cell` is a `[runtime]` entity: its `rows` are seeded into the kernel, and the host is asked for nothing.
fn drive(server: &EmbeddedServer, request: EventRequest, rows: &[&str]) -> EventResponse {
    let mut asked: Vec<IoRequest> = Vec::new();
    let cells: Vec<Value> = rows.iter().map(|id| row(id)).collect();
    server.seed_rows("Cell", &cells).unwrap();
    let mut progress = server.start("Board", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| {
                        asked.push(pending.request.clone());
                        IoReply {
                            id: pending.id,
                            answer: match pending.request {
                                IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(rows
                                    .iter()
                                    .map(|id| Arc::new(row(id)))
                                    .collect())),
                                IoRequest::ReadRow { id, .. } => IoAnswer::Row(Ok(row(&id))),
                                other => panic!("the fixture asks for {other:?}"),
                            },
                        }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn row(id: &str) -> Value {
    from_json_value(&json!({ "id": id })).unwrap()
}

fn tick(trait_name: &str, entity_id: Option<&str>) -> EventRequest {
    EventRequest {
        event: tick_event_key("beat"),
        run_tick: Some(RunTick {
            trait_name: trait_name.to_string(),
            tick: "beat".to_string(),
        }),
        target_trait: Some(trait_name.to_string()),
        entity_id: entity_id.map(str::to_string),
        ..Default::default()
    }
}

fn minted_ticks(server: &EmbeddedServer) -> Vec<EventRequest> {
    server.drive_due(0);
    server.drive_due(10).requests.into_values().flatten().collect()
}

fn named_tick(ticks: &[EventRequest], trait_name: &str) -> EventRequest {
    ticks
        .iter()
        .find(|request| request.run_tick.as_ref().is_some_and(|tick| tick.trait_name == trait_name))
        .cloned()
        .unwrap_or_else(|| panic!("the kernel minted no tick for {trait_name}: {ticks:?}"))
}

fn minted_tick(server: &EmbeddedServer, trait_name: &str) -> EventRequest {
    named_tick(&minted_ticks(server), trait_name)
}

fn start(trait_name: &str) -> EventRequest {
    EventRequest {
        event: "START".to_string(),
        target_trait: Some(trait_name.to_string()),
        ..Default::default()
    }
}

#[test]
fn runtime_singleton_and_literal_singleton_row_keep_distinct_frames() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    support::mount_session(&server, "Board", "tab-1");
    start_done(&server, EventRequest { client_id: Some("tab-1".to_string()), ..start("Scoped") });
    let held = |entity: Option<&str>| {
        server.kernel().host_turn(Some("tab-1")).held_states(&["Scoped".to_string()], entity).remove("Scoped")
    };
    assert_eq!(held(None).as_deref(), Some("running"));
    assert_eq!(held(Some("singleton")).as_deref(), Some("idle"));
}

fn emitted(response: &EventResponse) -> Vec<&str> {
    response
        .emitted_events
        .iter()
        .map(|e| e.event.as_str())
        .collect()
}

#[test]
fn a_background_tick_fires_with_no_client_mounted() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = drive(&server, minted_tick(&server, "Background"), &["a"]);
    assert_eq!(emitted(&response), ["BG_PULSE"]);
}

#[test]
fn an_unmounted_trait_s_tick_is_paused() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = drive(&server, tick("Scoped", None), &["a"]);
    assert!(emitted(&response).is_empty());
    assert!(response.success);
}

fn mount_request(client: &str, trait_name: &str) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        client_id: Some(client.to_string()),
        mount: Some(vec![MountSeed { r#trait: trait_name.to_string(), event: LifecycleEvent::Init }]),
        ..Default::default()
    }
}

fn unmount_request(client: &str, trait_name: &str) -> EventRequest {
    release_request(client, &[trait_name])
}

fn release_request(client: &str, traits: &[&str]) -> EventRequest {
    EventRequest {
        event: UNMOUNT_EVENT.to_string(),
        client_id: Some(client.to_string()),
        unmount: Some(traits.iter().map(|t| t.to_string()).collect()),
        ..Default::default()
    }
}

fn start_done(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start("Board", request).unwrap() {
        ServerProgress::Done(response) => response,
        other => panic!("expected a finished request, got {other:?}"),
    }
}

#[test]
fn mounting_the_trait_starts_its_tick_and_unmounting_pauses_it_again() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Board", vec!["Scoped".to_string()]);
    assert_eq!(
        emitted(&drive(&server, minted_tick(&server, "Scoped"), &["a"])),
        ["SCOPED_PULSE"]
    );
    server.unmount_client("tab-1", "Board", vec!["Scoped".to_string()]);
    assert!(emitted(&drive(&server, tick("Scoped", None), &["a"])).is_empty());
}

#[test]
fn control_mounting_another_trait_does_not_start_this_tick() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Board", vec!["Background".to_string()]);
    assert!(emitted(&drive(&server, tick("Scoped", None), &["a"])).is_empty());
}

#[test]
fn a_mount_request_enters_the_ledger_and_an_unmount_request_leaves_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    start_done(&server, mount_request("tab-1", "Scoped"));
    assert_eq!(emitted(&drive(&server, minted_tick(&server, "Scoped"), &["a"])), ["SCOPED_PULSE"]);
    let left = start_done(&server, unmount_request("tab-1", "Scoped"));
    assert!(left.success && !left.transitioned);
    assert!(emitted(&drive(&server, tick("Scoped", None), &["a"])).is_empty());
}

// EXEC-TICK-6: a page's traits leave in one release per orbital.
#[test]
fn one_unmount_request_releases_every_trait_it_names() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    start_done(&server, mount_request("tab-1", "Scoped"));
    start_done(&server, mount_request("tab-1", "InRunning"));
    let left = start_done(&server, release_request("tab-1", &["Scoped", "InRunning"]));
    assert!(left.success && !left.transitioned);
    assert!(!server.kernel().trait_mounted("Scoped"));
    assert!(!server.kernel().trait_mounted("InRunning"));
}

#[test]
fn control_an_unmount_request_releases_only_the_traits_it_names() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    start_done(&server, mount_request("tab-1", "Scoped"));
    start_done(&server, mount_request("tab-1", "InRunning"));
    start_done(&server, release_request("tab-1", &["Scoped"]));
    assert!(!server.kernel().trait_mounted("Scoped"));
    assert!(server.kernel().trait_mounted("InRunning"));
}

#[test]
fn an_unmount_request_that_names_its_trait_as_the_target_is_refused_and_releases_nothing() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    start_done(&server, mount_request("tab-1", "Scoped"));
    let refused = start_done(&server, EventRequest {
        event: UNMOUNT_EVENT.to_string(),
        client_id: Some("tab-1".to_string()),
        target_trait: Some("Scoped".to_string()),
        ..Default::default()
    });
    assert!(!refused.success);
    assert!(refused.error.as_deref().unwrap_or("").contains("`unmount`"), "{:?}", refused.error);
    assert!(server.kernel().trait_mounted("Scoped"));
}

/// `Browser` is a `[client]` trait a route page places, `Headless` one only the boot page places, `Server` a server
/// trait's `[background]` tick and `Mounted` a server trait's plain one.
fn placed() -> OrbitalSchema {
    let client = |name: &str, emit: &str| {
        let mut def = trait_with_tick(name, emit, false, None);
        def["dispatch"] = json!("client");
        def
    };
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                client("Browser", "BROWSER_PULSE"),
                client("Headless", "HEADLESS_PULSE"),
                trait_with_tick("Server", "SERVER_PULSE", true, None),
                trait_with_tick("Mounted", "MOUNTED_PULSE", false, None),
            ],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "Browser" }, { "ref": "Mounted" }] },
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Headless" }] }
            ]
        }]
    }))
    .unwrap()
}

fn passed(server: &EmbeddedServer) -> Vec<String> {
    server.mount_client("tab-1", "Board", vec!["Browser".to_string()]);
    server.tick_pass(0);
    server.tick_pass(10).into_iter().flat_map(|(_, ticks)| ticks).map(|f| f.trait_name).collect()
}

fn split_server() -> EmbeddedServer {
    EmbeddedServer::with_halves(placed(), ProgramHalves::Split, orbital_core_runtime::config::HostScheduler::CallingThread, None).unwrap()
}

// EXEC-TICK-3: a tick is fired by the one kernel that steps its trait.
#[test]
fn a_split_server_leaves_a_route_placed_client_traits_tick_to_the_browser() {
    let names = passed(&split_server());
    assert!(!names.iter().any(|n| n == "Browser"), "{names:?}");
    for name in ["Headless", "Server"] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
}

#[test]
fn control_a_whole_program_server_fires_server_and_client_ticks() {
    let names = passed(&EmbeddedServer::new(placed(), crate::support::SCHEDULER).unwrap());
    for name in ["Browser", "Headless", "Server"] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
}

#[test]
fn a_split_servers_forked_session_stays_split() {
    let names = passed(&split_server().fork_session().unwrap());
    assert!(!names.iter().any(|n| n == "Browser"), "{names:?}");
}

#[test]
fn a_split_server_answers_a_posted_client_tick_without_running_it_whoever_asks() {
    let server = split_server();
    start_done(&server, mount_request("tab-1", "Browser"));
    for client_id in [Some("tab-1".to_string()), None] {
        let response = drive(&server, EventRequest { client_id, ..tick("Browser", None) }, &["a"]);
        assert!(response.success);
        assert!(emitted(&response).is_empty());
    }
}

/// The ticks of `Browser` and `Mounted` a browser's kernel over [`placed`] runs while its page holds both.
fn browser_runs(halves: ProgramHalves) -> (bool, bool) {
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.environment = RuntimeEnvironment::Client;
    config.halves = halves;
    let kernel = support::TestKernel::client().config(config).register(placed());
    kernel.mount_client("tab-1", "Board", ["Browser", "Mounted"]);
    (kernel.tick_runs("Browser", "beat"), kernel.tick_runs("Mounted", "beat"))
}

#[test]
fn a_split_browser_kernel_fires_its_client_ticks_and_no_server_traits() {
    assert_eq!(browser_runs(ProgramHalves::Split), (true, false));
}

#[test]
fn control_a_whole_program_browser_kernel_fires_both() {
    assert_eq!(browser_runs(ProgramHalves::Whole), (true, true));
}

// EXEC-TICK-6: the kernel keeps who has mounted what; a tick fires while some client holds its trait.
#[test]
fn a_trait_two_clients_mounted_ticks_until_the_last_one_leaves() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    start_done(&server, mount_request("tab-1", "Scoped"));
    start_done(&server, mount_request("tab-2", "Scoped"));
    start_done(&server, unmount_request("tab-1", "Scoped"));
    assert_eq!(emitted(&drive(&server, minted_tick(&server, "Scoped"), &["a"])), ["SCOPED_PULSE"]);
    start_done(&server, unmount_request("tab-2", "Scoped"));
    assert!(emitted(&drive(&server, tick("Scoped", None), &["a"])).is_empty());
}

#[test]
fn releasing_a_client_unmounts_everything_it_held_and_only_its_own() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Board", vec!["Scoped".to_string(), "InRunning".to_string()]);
    server.mount_client("tab-2", "Board", vec!["InRunning".to_string()]);
    server.release_client("tab-1");
    assert!(emitted(&drive(&server, tick("Scoped", None), &["a"])).is_empty());
    assert!(server.kernel().trait_mounted("InRunning"), "control: tab-2 still holds it");
    server.release_client("tab-2");
    assert!(!server.kernel().trait_mounted("InRunning"));
}

#[test]
fn a_mount_naming_no_client_is_no_clients_and_a_forked_session_keeps_the_ledger() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let mut boot = mount_request("x", "Scoped");
    boot.client_id = None;
    start_done(&server, boot);
    assert!(!server.kernel().trait_mounted("Scoped"));
    start_done(&server, mount_request("tab-1", "Scoped"));
    let fork = server.fork_session().unwrap();
    assert!(fork.kernel().trait_mounted("Scoped"));
}

#[test]
fn the_tick_pass_names_the_declaring_orbital() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Board", vec!["Scoped".to_string()]);
    let fired = server.tick_pass(0);
    assert!(fired.is_empty(), "the first pass only captures the phase");
    let fired = server.tick_pass(10);
    let names: Vec<(&str, &str, &str)> =
        fired
            .iter()
            .flat_map(|(orbital, ticks)| ticks.iter().map(move |f| (orbital.as_str(), f.trait_name.as_str(), f.tick.as_str())))
            .collect();
    assert!(names.contains(&("Board", "Scoped", "beat")), "{names:?}");
    assert!(names.contains(&("Board", "Background", "beat")), "{names:?}");
    assert!(names.iter().all(|(orbital, _, _)| *orbital == "Board"));
}

/// `Watcher` hears `MOVED` from `Mover`, and `TURNED` from each of `Left` and `Right`; `Loose` also declares `MOVED`.
fn relay_server() -> EmbeddedServer {
    let cell = |name: &str, emits: &str, listens: Json| {
        json!({ "name": name, "linkedEntity": "Cell", "emits": [{ "event": emits }], "listens": listens,
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                cell("Mover", "MOVED", json!([])),
                cell("Loose", "MOVED", json!([])),
                cell("Left", "TURNED", json!([])),
                cell("Right", "TURNED", json!([])),
                cell("Watcher", "SEEN", json!([
                    { "event": "MOVED", "source": { "kind": "trait", "trait": "Mover" } },
                    { "event": "TURNED", "source": { "kind": "trait", "trait": "Left" } },
                    { "event": "TURNED", "source": { "kind": "trait", "trait": "Right" } }
                ])),
            ]
        }]
    }))
    .unwrap();
    EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
}

fn posted(target: &str, event: &str, source: &str) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some(target.to_string()),
        source_trait: Some(source.to_string()),
        tick: Some("beat".to_string()),
        ..Default::default()
    }
}

fn post(server: &EmbeddedServer, request: EventRequest) {
    let progress = server.start("Board", request).unwrap();
    assert!(matches!(progress, ServerProgress::Done(_)), "{progress:?}");
}

/// The emitter of each live item the post leaves, past the old 50 ms relay window.
fn relayed_from(server: &EmbeddedServer, request: EventRequest) -> Vec<Option<String>> {
    server.tick_pause();
    post(server, request);
    server.next_wake_in_ms(0);
    server.wake(1_000).relayed.into_iter().map(|item| item.source.r#trait).collect()
}

// EXEC-TICK-7: a tick-stamped post reaches no peer on its own; only an emit a peer listens for does.
#[test]
fn c50_a_tick_stamped_post_reaches_no_peer_unless_an_emit_does() {
    assert_eq!(relayed_from(&relay_server(), posted("Watcher", "MOVED", "Loose")), Vec::<Option<String>>::new());
}

#[test]
fn a_post_of_an_emission_its_target_does_not_hear_leaves_no_live_item() {
    assert_eq!(relayed_from(&relay_server(), posted("Loose", "MOVED", "Mover")), Vec::<Option<String>>::new());
}

#[test]
fn a_post_naming_one_of_several_declared_emitters_leaves_no_live_item() {
    for named in ["Right", "Left"] {
        assert_eq!(relayed_from(&relay_server(), posted("Watcher", "TURNED", named)), Vec::<Option<String>>::new());
    }
}

#[test]
fn among_several_declared_emitters_a_post_naming_none_of_them_leaves_no_live_item() {
    assert_eq!(relayed_from(&relay_server(), posted("Watcher", "TURNED", "Mover")), Vec::<Option<String>>::new());
    let unnamed = EventRequest { source_trait: None, ..posted("Watcher", "TURNED", "Left") };
    assert_eq!(relayed_from(&relay_server(), unnamed), Vec::<Option<String>>::new());
}

/// The relay items of one due tick no client asked for, over a trait `ana` and `bo` mounted and signed in to, whose
/// guard admits only `admitted`'s run.
fn due_tick_relayed_when_only(admitted: &str) -> usize {
    let mut schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Pulse", "linkedEntity": "Cell", "emits": [{ "event": "PULSED" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "beat", "interval": 10, "guard": ["=", "@user.id", admitted], "effects": [["emit", "PULSED", {}]] }]
            }]
        }]
    }))
    .unwrap();
    schema.orbitals.extend(support::identity::program(&[]).orbitals);
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    for client in ["ana", "bo"] {
        let signed = support::identity::sign_in_server(&server, client, client, json!({}));
        assert!(signed.success, "{:?}", signed.error);
        start_done(&server, mount_request(client, "Pulse"));
    }
    let due = minted_tick(&server, "Pulse");
    server.tick_pause();
    post(&server, due);
    server.next_wake_in_ms(0);
    server.wake(1_000).relayed.len()
}

#[test]
fn a_due_tick_a_session_stepped_leaves_no_live_item_for_an_unlistened_emit() {
    for admitted in ["ana", "bo"] {
        assert_eq!(due_tick_relayed_when_only(admitted), 0, "only {admitted}'s run stepped");
    }
}

#[test]
fn control_a_due_tick_no_session_could_step_relays_nothing() {
    assert_eq!(due_tick_relayed_when_only("cy"), 0);
}

/// The relay items of one due tick over rows `a` and `b`, whose guard admits only the row `admitted`. The rows of an
/// unkeyed trait share its one state, so only the row's own data can tell them apart (EXEC-TICK-5).
fn due_tick_relayed_over_rows(admitted: &str) -> usize {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Pulse", "linkedEntity": "Cell", "emits": [{ "event": "PULSED" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "beat", "interval": 10, "runsInBackground": true, "guard": ["=", "@entity.id", admitted],
                    "effects": [["emit", "PULSED", {}]] }]
            }]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    server.seed_rows("Cell", &[row("a"), row("b")]).unwrap();
    let due = minted_tick(&server, "Pulse");
    server.tick_pause();
    post(&server, due);
    server.next_wake_in_ms(0);
    server.wake(1_000).relayed.len()
}

#[test]
fn a_due_tick_over_rows_leaves_no_live_item_for_an_unlistened_emit() {
    for admitted in ["a", "b"] {
        assert_eq!(due_tick_relayed_over_rows(admitted), 0, "only row {admitted} stepped");
    }
}

#[test]
fn control_a_due_tick_no_row_could_step_relays_nothing() {
    assert_eq!(due_tick_relayed_over_rows("c"), 0);
}

#[test]
fn a_tick_stamped_post_from_a_client_leaves_no_live_item() {
    let server = relay_server();
    start_done(&server, mount_request("tab-1", "Watcher"));
    post(&server, EventRequest { client_id: Some("tab-1".to_string()), ..posted("Watcher", "MOVED", "Mover") });
    server.next_wake_in_ms(1_000);
    assert!(server.wake(1_050).relayed.is_empty());
}

#[test]
fn a_tick_stamped_post_opens_no_window_and_names_no_wake() {
    let server = relay_server();
    server.tick_pause();
    post(&server, posted("Watcher", "MOVED", "Mover"));
    assert_eq!(server.next_wake_in_ms(1_000), None);
}

#[test]
fn control_c50_a_ticks_listened_emit_reaches_the_peer() {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                trait_with_tick("Mover", "MOVED", true, None),
                { "name": "Watcher", "linkedEntity": "Cell", "dispatch": "client",
                  "listens": [{ "event": "MOVED", "source": { "kind": "trait", "trait": "Mover" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }
            ],
            "pages": [
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Mover" }] },
                { "name": "Home", "path": "/", "traits": [{ "ref": "Watcher" }] }
            ]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    start_done(&server, mount_request("peer", "Watcher"));
    let response = drive(&server, minted_tick(&server, "Mover"), &[]);
    let items = server.kernel().live_items_of(&response, None);
    let moved = items.iter().find(|item| item.event == "MOVED").expect("a boot trait's emit is a live item");
    let item = serde_json::to_string(moved).unwrap();
    assert!(server.live_item_for_client(&item, Some("peer")).unwrap().is_some());
    assert!(server.live_item_for_client(&item, Some("stranger")).unwrap().is_none(), "control: a client that mounted no listener hears nothing");
}

// Control: a request with no tick opens no window and names no wake.
#[test]
fn control_an_unstamped_request_names_no_wake() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.tick_pause();
    post(&server, start("Scoped"));
    assert_eq!(server.next_wake_in_ms(0), None);
}

#[test]
fn a_tick_over_a_runtime_entity_with_no_rows_runs_once_on_the_singleton_frame() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = drive(&server, minted_tick(&server, "Background"), &[]);
    assert_eq!(emitted(&response), ["BG_PULSE"]);
}

#[test]
fn control_a_runtime_entity_with_rows_ticks_once_per_row_and_not_also_on_the_singleton() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = drive(&server, minted_tick(&server, "Background"), &["a", "b"]);
    assert_eq!(emitted(&response), ["BG_PULSE", "BG_PULSE"]);
}

#[test]
fn control_an_unmounted_trait_s_tick_stays_paused_when_the_entity_has_no_rows() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    assert!(emitted(&drive(&server, tick("Scoped", None), &[])).is_empty());
}

#[test]
fn a_tick_runs_over_every_row_of_its_entity() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = drive(&server, minted_tick(&server, "Background"), &["a", "b", "c"]);
    assert_eq!(emitted(&response), ["BG_PULSE", "BG_PULSE", "BG_PULSE"]);
}

#[test]
fn an_entity_id_runs_the_tick_for_that_row_alone() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = drive(&server, tick("Background", Some("b")), &["a", "b", "c"]);
    assert_eq!(emitted(&response), ["BG_PULSE"]);
}

/// A non-keyed trait whose row tick emits `PING` in `open`; only its arm in `open` emits `HIT`.
fn pinger() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Pinger", "linkedEntity": "Cell",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }],
                    "events": [{ "key": "START", "name": "START" }, { "key": "PING", "name": "PING" }],
                    "transitions": [
                        { "from": "idle", "to": "open", "event": "START" },
                        { "from": "open", "to": "open", "event": "PING", "effects": [["emit", "HIT", {}]] }
                    ]
                },
                "ticks": [{ "name": "beat", "interval": 10, "runsInBackground": true, "appliesTo": ["open"], "effects": [["emit", "PING", {}]] }],
                "emits": [{ "event": "PING" }, { "event": "HIT" }]
            }]
        }]
    }))
    .unwrap()
}

fn hits(rows: &[&str]) -> usize {
    let server = EmbeddedServer::new(pinger(), crate::support::SCHEDULER).unwrap();
    // Both requests are one session's: an unnamed one is a visitor of its own.
    support::mount_session(&server, "Board", "tab-1");
    let of_tab = |request: EventRequest| EventRequest { client_id: Some("tab-1".to_string()), ..request };
    drive(&server, of_tab(start("Pinger")), rows);
    emitted(&drive(&server, of_tab(tick("Pinger", None)), rows)).iter().filter(|event| **event == "HIT").count()
}

#[test]
fn a_row_ticks_own_emit_reaches_the_non_keyed_traits_one_state() {
    assert_eq!(hits(&["a", "b"]), 2);
}

#[test]
fn control_a_rowless_ticks_own_emit_reaches_the_non_keyed_traits_one_state() {
    assert_eq!(hits(&[]), 1);
}

#[test]
fn edge_a_tick_over_a_persistent_entity_with_no_rows_fires_nothing() {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "persistent", "collection": "cells", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [trait_with_tick("Background", "BG_PULSE", true, None)]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    assert!(emitted(&drive(&server, minted_tick(&server, "Background"), &[])).is_empty());
}

#[test]
fn a_tick_runs_only_in_a_listed_state() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let due = minted_ticks(&server);
    assert!(!due.iter().any(|request| request.run_tick.as_ref().is_some_and(|tick| tick.trait_name == "InRunning")), "idle: no tick is due: {due:?}");
    assert!(emitted(&drive(&server, tick("InRunning", None), &["a"])).is_empty(), "a posted one is judged when it runs");
    start_done(&server, mount_request("tab-1", "InRunning"));
    drive(&server, EventRequest { client_id: Some("tab-1".to_string()), ..start("InRunning") }, &["a"]);
    let held = EventRequest { client_id: Some("tab-1".to_string()), ..tick("InRunning", None) };
    assert_eq!(emitted(&drive(&server, held, &["a"])), ["RUNNING_PULSE"]);
}

#[test]
fn control_an_empty_applies_to_list_runs_in_every_state() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    assert_eq!(
        emitted(&drive(&server, minted_tick(&server, "EmptyList"), &["a"])),
        ["EMPTY_PULSE"]
    );
}

#[test]
fn a_tick_the_trait_does_not_declare_is_an_inert_rejection() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let mut request = tick("Background", None);
    request.run_tick = Some(RunTick {
        trait_name: "Background".to_string(),
        tick: "nope".to_string(),
    });
    let response = drive(&server, request, &["a"]);
    assert!(response.success);
    assert!(!response.transitioned);
    assert_eq!(
        response.rejections.expect("a rejection")[0].code,
        orbital_core_runtime::effects::response::TransitionRejectionCode::NoDispatchableTraits
    );
}

// EXEC-STEP-5 with EXEC-RENDER-4: a step that does not fire re-renders what the slot holds, not the first arm that enters the state.
mod unfired_step_render {
    use super::*;

    fn painter() -> OrbitalSchema {
        let say =
            |text: &str| json!(["render-ui", "main", { "type": "typography", "content": text }]);
        from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Board",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Painter", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "GO", "name": "Go" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [say("first")] },
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [say("second")] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap()
    }

    fn send(server: &EmbeddedServer, event: &str) -> EventResponse {
        drive(
            server,
            EventRequest {
                event: event.to_string(),
                target_trait: Some("Painter".to_string()),
                client_id: Some("tab-1".to_string()),
                ..Default::default()
            },
            &[],
        )
    }

    fn mounted() -> EmbeddedServer {
        let server = EmbeddedServer::new(painter(), crate::support::SCHEDULER).unwrap();
        support::mount_session(&server, "Board", "tab-1");
        server
    }

    fn painted(response: &EventResponse) -> Vec<String> {
        response
            .client_effects()
            .into_iter()
            .map(|effect| {
                serde_json::to_value(effect).unwrap()[2]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn an_unfired_step_repaints_what_the_slot_holds_not_the_first_arm_that_enters_the_state() {
        let server = mounted();
        assert_eq!(painted(&send(&server, "INIT")), ["first"]);
        assert_eq!(painted(&send(&server, "GO")), ["second"]);
        let unfired = send(&server, "NOPE");
        assert!(!unfired.transitioned);
        assert_eq!(painted(&unfired), ["second"]);
    }

    #[test]
    fn control_an_unfired_step_on_a_trait_that_has_painted_nothing_shows_the_state_s_entering_render(
    ) {
        let server = mounted();
        assert_eq!(painted(&send(&server, "NOPE")), ["first"]);
    }

    #[test]
    fn control_a_later_fired_arm_replaces_what_an_unfired_step_repaints() {
        let server = mounted();
        send(&server, "GO");
        send(&server, "INIT");
        assert_eq!(painted(&send(&server, "NOPE")), ["first"]);
    }
}

// Launchpad shape (std-system-stats): a `[runtime]` singleton row, a `[background]` tick guarded on a row field, and the
// field set by an event a client's request delivers; the tick pass must then fire the tick (EXEC-TICK-5, EXEC-OWNER-1).
mod guarded_on_a_client_set_field {
    use super::*;

    fn meter() -> OrbitalSchema {
        from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Board",
                "entity": { "name": "Run", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "active", "type": "boolean", "default": false }
                ] },
                "traits": [{
                    "name": "Meter", "linkedEntity": "Run",
                    "stateMachine": {
                        "states": [{ "name": "ready", "isInitial": true }],
                        "events": [{ "key": "STATS_START", "name": "STATS_START" }],
                        "transitions": [{ "from": "ready", "to": "ready", "event": "STATS_START", "effects": [["set", "@entity.active", true]] }]
                    },
                    "ticks": [{ "name": "sampleDue", "interval": 10, "runsInBackground": true, "guard": "@entity.active", "effects": [["emit", "STATS_SAMPLE", {}]] }],
                    "emits": [{ "event": "STATS_SAMPLE" }]
                }],
                "pages": [{ "name": "Machine", "path": "", "protocol": "boot", "traits": [{ "ref": "Meter" }] }]
            }]
        }))
        .unwrap()
    }

    fn drive_rows(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
        let mut progress = server.start("Board", request).unwrap();
        loop {
            match progress {
                ServerProgress::Done(response) => return response,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match pending.request {
                                IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(Vec::new())),
                                other => panic!("the fixture asks for {other:?}"),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).unwrap();
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
    }

    #[test]
    fn a_boot_traits_background_tick_sees_the_field_a_viewers_delivery_from_another_trait_set() {
        let server = EmbeddedServer::new(meter(), crate::support::SCHEDULER).unwrap();
        drive_rows(&server, super::mount_request("tab-1", "Meter"));
        let started = EventRequest {
            event: "STATS_START".to_string(),
            target_trait: Some("Meter".to_string()),
            client_id: Some("tab-1".to_string()),
            delivery: Some(from_json_value(&json!({ "event": "STATS_START", "source": { "trait": "Home" } })).unwrap()),
            ..Default::default()
        };
        drive_rows(&server, started);
        assert!(server.tick_pass(0).is_empty(), "the first pass only captures the phase");
        let due = super::named_tick(&server.drive_due(10).requests.into_values().flatten().collect::<Vec<_>>(), "Meter");
        assert_eq!(emitted(&drive_rows(&server, due)), ["STATS_SAMPLE"], "the tick sees the field the client's event set");
    }

    #[test]
    fn control_a_program_owned_background_tick_sees_the_field_a_program_dispatch_set() {
        let server = EmbeddedServer::new(meter(), crate::support::SCHEDULER).unwrap();
        let started = EventRequest {
            event: "STATS_START".to_string(),
            target_trait: Some("Meter".to_string()),
            ..Default::default()
        };
        drive_rows(&server, started);
        assert!(server.tick_pass(0).is_empty(), "the first pass only captures the phase");
        let due = super::named_tick(&server.drive_due(10).requests.into_values().flatten().collect::<Vec<_>>(), "Meter");
        assert_eq!(emitted(&drive_rows(&server, due)), ["STATS_SAMPLE"], "the tick sees the field the client's event set");
    }
}

#[test]
fn a_shared_trait_use_ticks_as_its_flat_twin_does() {
    let body = trait_with_tick("Beat", "BG_PULSE", true, None);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "body": body, "binding": { "name": "First" } }, { "body": body, "binding": { "name": "Second" } }]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let ticks = minted_ticks(&server);
    for used in ["First", "Second"] {
        assert_eq!(emitted(&drive(&server, named_tick(&ticks, used), &["a"])), ["BG_PULSE"], "{used}");
    }
}

// G-ORBITAL-CORE-422: a declared tick the clock names 0 ms for is named by the kernel, so a host that wakes at 0 ms again
// and again can log which tick holds it.
#[test]
fn a_declared_tick_due_now_is_named_as_the_zero_wake() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let kernel = server.kernel();
    let sources = kernel.zero_wake_sources(1_000);
    assert!(sources.iter().any(|s| s.contains("interval tick") && s.contains(".beat")), "the uncaptured tick is named: {sources:?}");
    server.tick_pass(1_000);
    assert!(kernel.zero_wake_sources(1_001).is_empty(), "control: a captured 10 ms tick 1 ms later names no zero wake");
}
