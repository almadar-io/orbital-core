// EXEC-DIST-19 on the embedded server (the JS hosts' kernel): a request naming a client runs in that client's session,
// and the kernel frees a session once its live streams have all dropped and nothing of its own runs. Native twins:
// the session tests of orbital-shell-rust `host::runtime`.

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, PageSight, RequestPlace};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use orbital_core_base::schema::types::OrbitalSchema;
use serde_json::json;
use std::sync::Arc;
use crate::support::mount_session;

fn schema() -> OrbitalSchema {
    from_json_value(&schema_json()).unwrap()
}

fn schema_json() -> serde_json::Value {
    json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Draft", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }, { "name": "seen", "type": "string" }, { "name": "who", "type": "string" }] },
            "traits": [{ "name": "Editor", "linkedEntity": "Draft",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.name", "fresh"]] },
                        { "from": "idle", "to": "idle", "event": "SET", "effects": [["set", "@entity.name", "@payload.name"]] },
                        { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["set", "@entity.seen", "@entity.name"]] },
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [["call-service", "svc", "work", {}]] },
                        { "from": "idle", "to": "idle", "event": "ASK_LATER", "effects": [["call-service", "svc", "work", {}, { "key": "work", "emit": { "success": "WORKED" } }]] },
                        { "from": "idle", "to": "idle", "event": "WORKED", "effects": [] },
                        { "from": "idle", "to": "idle", "event": "READ_ENDED", "effects": [["program/inputs", { "ended": ["tab-a", "tab-b"] }, { "emit": { "success": "ENDED_READ" } }]] },
                        { "from": "idle", "to": "idle", "event": "ENDED_READ", "effects": [["set", "@entity.seen", ["str/join", "@payload.value.ended", ","]]] }
                    ] } }]
        }]
    })
}

fn request(event: &str, client: &str, name: Option<&str>) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Editor".to_string()),
        client_id: Some(client.to_string()),
        payload: name.map(|name| from_json_value(&json!({ "name": name })).unwrap()),
        ..Default::default()
    }
}

fn done(progress: ServerProgress) -> EventResponse {
    match progress {
        ServerProgress::Done(response) => response,
        ServerProgress::Await { .. } => panic!("the dispatch asked the host for something"),
        ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
    }
}

fn name_in(response: &EventResponse) -> serde_json::Value {
    let mut frames = std::collections::BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()["Editor"]["seen"].clone()
}

#[test]
fn exec_dist_9_a_clients_frame_is_its_own_session_and_another_client_does_not_overwrite_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    mount_session(&server, "Main", "tab-b");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    done(server.start("Main", request("SET", "tab-b", Some("cli"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-b", None)).unwrap())), json!("cli"));
}

#[test]
fn exec_dist_9_a_session_is_freed_once_its_live_stream_drops_and_a_later_request_is_refused() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()));
    assert!(server.close_session_stream(stream));
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "the quiet session was freed");
    let refused = server.start("Main", request("LOOK", "tab-a", None)).expect_err("an ended session refuses a request");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
}

#[test]
fn exec_dist_9_control_a_session_with_an_open_stream_keeps_its_frame() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let _stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()));
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

#[test]
fn exec_dist_9_a_parked_dispatch_keeps_its_session_until_it_ends() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    server.close_session_stream(stream);
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()), "a running request keeps its session");
    let replies = requests
        .into_iter()
        .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
        .collect();
    done(server.resume(flight, replies).unwrap());
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "freed once its last request ended");
}

#[test]
fn exec_dist_9_control_a_session_whose_stream_never_opened_is_never_freed_without_a_host_expiry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(40));
    server.tick_pass(1000);
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()));
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

const SHORT_EXPIRY: std::time::Duration = std::time::Duration::from_millis(30);

fn past_the_expiry(server: &EmbeddedServer) {
    std::thread::sleep(SHORT_EXPIRY * 2);
    server.tick_pass(1000);
}

/// G-CROSS-590: a session that never opened its live stream is freed once quiet past the expiry its host declared, on
/// the host's tick pass; its next request is refused as an ended session's.
#[test]
fn exec_dist_9_a_session_whose_stream_never_opened_is_freed_once_quiet_past_the_hosts_expiry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()), "kept while inside the expiry");
    past_the_expiry(&server);
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "freed past the expiry");
    let refused = server.start("Main", request("LOOK", "tab-a", None)).expect_err("an expired session refuses a request");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
}

#[test]
fn exec_dist_9_control_a_session_with_an_open_stream_outlives_the_unconnected_expiry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    let _stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    past_the_expiry(&server);
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

#[test]
fn edge_a_session_whose_stream_opened_and_dropped_keeps_the_stream_rule_not_the_expiry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(std::time::Duration::from_secs(3600)));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    server.close_session_stream(stream);
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "freed when its stream dropped, an hour early");
}

/// The page of `client` says what it is.
fn page_says(server: &EmbeddedServer, client: &str, sight: PageSight) {
    let said = EventRequest { client_id: Some(client.to_string()), sight: Some(sight), ..Default::default() };
    assert!(done(server.start("Main", said).unwrap()).success);
}

/// `request` as the client kernel `by` numbers it.
fn numbered(request: EventRequest, by: &str, number: u64) -> EventRequest {
    EventRequest { order: Some(RequestPlace { by: by.to_string(), number, floor: 1 }), ..request }
}

fn says(client: &str, sight: PageSight) -> EventRequest {
    EventRequest { client_id: Some(client.to_string()), sight: Some(sight), ..Default::default() }
}

fn held(server: &EmbeddedServer, client: &str) -> bool {
    server.kernel().frame_sessions().contains(&client.to_string())
}

const LONG_EXPIRY: std::time::Duration = std::time::Duration::from_secs(3600);

#[test]
fn exec_dist_9_a_page_out_of_sight_keeps_its_session_when_its_stream_closes() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    page_says(&server, "tab-a", PageSight::Hidden);
    server.close_session_stream(stream);
    assert!(held(&server, "tab-a"), "the page said it is out of sight");
    let back = server.open_session_stream("tab-a");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
    server.close_session_stream(back);
    assert!(!held(&server, "tab-a"), "a stream opened since: the next drop with no word is a closed tab");
}

#[test]
fn exec_dist_9_a_page_out_of_sight_longer_than_the_expiry_loses_its_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    past_the_expiry(&server);
    page_says(&server, "tab-a", PageSight::Hidden);
    server.close_session_stream(stream);
    assert!(held(&server, "tab-a"), "its quiet time starts when its stream closes");
    assert!(server.next_wake_in_ms(0).is_some(), "the clock wakes to end it");
    past_the_expiry(&server);
    assert!(!held(&server, "tab-a"));
}

#[test]
fn exec_dist_9_a_tab_closed_while_out_of_sight_ends_its_session_at_once() {
    for closed_first in [false, true] {
        let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
        mount_session(&server, "Main", "tab-a");
        server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
        let stream = server.open_session_stream("tab-a");
        done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
        page_says(&server, "tab-a", PageSight::Hidden);
        if closed_first {
            server.close_session_stream(stream);
            page_says(&server, "tab-a", PageSight::Closing);
        } else {
            page_says(&server, "tab-a", PageSight::Closing);
            server.close_session_stream(stream);
        }
        assert!(!held(&server, "tab-a"), "stream closed first: {closed_first}");
    }
}

#[test]
fn edge_a_host_with_no_expiry_keeps_no_page_out_of_sight() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    page_says(&server, "tab-a", PageSight::Hidden);
    server.close_session_stream(stream);
    assert!(!held(&server, "tab-a"));
}

#[test]
fn exec_dist_9_a_page_reloaded_while_out_of_sight_keeps_its_session_and_is_a_new_page() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    page_says(&server, "tab-a", PageSight::Hidden);
    server.close_session_stream(stream);
    // The reload, the old page's last word lost.
    mount_session(&server, "Main", "tab-a");
    let next = server.open_session_stream("tab-a");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
    server.close_session_stream(next);
    assert!(!held(&server, "tab-a"), "the new page never said it is out of sight");
}

#[test]
fn exec_dist_9_a_page_closed_out_of_sight_with_its_last_word_lost_ends_after_the_hosts_expiry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(std::time::Duration::from_secs(600)));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    page_says(&server, "tab-a", PageSight::Hidden);
    server.close_session_stream(stream);
    assert!(held(&server, "tab-a"));
    let wake = server.kernel().next_wake_in_ms(server.kernel().monotonic_ms());
    assert!(matches!(wake, Some(ms) if ms > 590_000 && ms <= 600_000), "the clock wakes ten minutes after the drop: {wake:?}");
    std::thread::sleep(SHORT_EXPIRY * 2);
    // The same quiet time read against a shorter expiry, so the test need not wait ten minutes.
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    server.tick_pass(1000);
    assert!(!held(&server, "tab-a"));
}

#[test]
fn exec_dist_9_a_page_out_of_sight_keeps_its_session_while_the_server_works_for_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    // The page says so while the server still answers it: the word waits for no turn.
    page_says(&server, "tab-a", PageSight::Hidden);
    server.close_session_stream(stream);
    past_the_expiry(&server);
    assert!(held(&server, "tab-a"), "work of its own keeps it past the expiry");
    let replies = requests
        .into_iter()
        .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
        .collect();
    done(server.resume(flight, replies).unwrap());
    assert!(held(&server, "tab-a"), "its quiet time starts when the work ends");
    past_the_expiry(&server);
    assert!(!held(&server, "tab-a"));
}

/// A hidden page's stream closed; the server has a session of it with one value set.
fn hidden_page(by: &str) -> EmbeddedServer {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
    done(server.start("Main", numbered(mount("tab-a", None), by, 1)).unwrap());
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", numbered(request("SET", "tab-a", Some("app")), by, 2)).unwrap());
    done(server.start("Main", numbered(says("tab-a", PageSight::Hidden), by, 3)).unwrap());
    server.close_session_stream(stream);
    assert!(held(&server, "tab-a"));
    server
}

#[test]
fn exec_dist_9_a_mount_a_hidden_page_makes_itself_keeps_its_word() {
    let server = hidden_page("page-1");
    done(server.start("Main", numbered(mount("tab-a", None), "page-1", 4)).unwrap());
    assert!(held(&server, "tab-a"));
    done(server.start("Main", numbered(says("tab-a", PageSight::Closing), "page-1", 5)).unwrap());
    assert!(!held(&server, "tab-a"), "the page that was hidden is closed: nothing is left to wait for");
}

#[test]
fn control_a_mount_of_another_page_over_a_hidden_one_waits_for_its_own_stream() {
    let server = hidden_page("page-1");
    done(server.start("Main", numbered(mount("tab-a", None), "page-2", 1)).unwrap());
    done(server.start("Main", numbered(says("tab-a", PageSight::Closing), "page-1", 4)).unwrap());
    assert!(held(&server, "tab-a"), "the page before it closing does not end the new one's session");
    let next = server.open_session_stream("tab-a");
    server.close_session_stream(next);
    assert!(!held(&server, "tab-a"), "the new page never said it is hidden");
}

#[test]
fn exec_dist_9_a_page_back_before_its_stream_opens_again_keeps_its_session() {
    let server = hidden_page("page-1");
    done(server.start("Main", numbered(says("tab-a", PageSight::Visible), "page-1", 4)).unwrap());
    assert!(held(&server, "tab-a"), "it is about to open its stream");
    let back = server.open_session_stream("tab-a");
    assert_eq!(name_in(&done(server.start("Main", numbered(request("LOOK", "tab-a", None), "page-1", 5)).unwrap())), json!("app"));
    server.close_session_stream(back);
    assert!(!held(&server, "tab-a"));
}

/// The page hid and came back while its stream stayed open: a tab that dies then is a closed tab.
#[test]
fn exec_dist_9_a_page_back_in_sight_with_its_stream_open_is_no_longer_hidden() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    page_says(&server, "tab-a", PageSight::Hidden);
    page_says(&server, "tab-a", PageSight::Visible);
    server.close_session_stream(stream);
    assert!(!held(&server, "tab-a"));
}

#[test]
fn edge_a_word_that_arrives_after_a_later_one_says_nothing() {
    let server = hidden_page("page-1");
    done(server.start("Main", numbered(says("tab-a", PageSight::Closing), "page-1", 6)).unwrap());
    assert!(!held(&server, "tab-a"));
    let server = hidden_page("page-1");
    let back = server.open_session_stream("tab-a");
    done(server.start("Main", numbered(says("tab-a", PageSight::Visible), "page-1", 5)).unwrap());
    done(server.start("Main", numbered(says("tab-a", PageSight::Hidden), "page-1", 4)).unwrap());
    server.close_session_stream(back);
    assert!(!held(&server, "tab-a"), "the page came back after it said it hid");
}

/// A request the closing page gave up before it left it never arrives: the word that follows is not kept waiting for it,
/// and is itself no gap for the next.
#[test]
fn exec_dist_9_a_pages_word_waits_for_no_request_made_before_it() {
    let server = hidden_page("page-1");
    done(server.start("Main", numbered(says("tab-a", PageSight::Closing), "page-1", 5)).unwrap());
    assert!(!held(&server, "tab-a"), "number 4 never came");

    let server = hidden_page("page-1");
    done(server.start("Main", numbered(says("tab-a", PageSight::Visible), "page-1", 4)).unwrap());
    assert_eq!(name_in(&done(server.start("Main", numbered(request("LOOK", "tab-a", None), "page-1", 5)).unwrap())), json!("app"));
}

/// The word of the page before a reload may arrive long after the new page mounted.
#[test]
fn edge_a_late_word_of_the_page_before_says_nothing_of_the_new_one() {
    let server = hidden_page("page-1");
    done(server.start("Main", numbered(mount("tab-a", None), "page-2", 1)).unwrap());
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", numbered(says("tab-a", PageSight::Hidden), "page-2", 2)).unwrap());
    done(server.start("Main", numbered(says("tab-a", PageSight::Closing), "page-1", 9)).unwrap());
    server.close_session_stream(stream);
    assert!(held(&server, "tab-a"), "the new page is hidden, whatever the old one says");
    done(server.start("Main", numbered(says("tab-a", PageSight::Closing), "page-2", 3)).unwrap());
    assert!(!held(&server, "tab-a"), "control: its own word still counts");
}

#[test]
fn edge_a_pages_word_sets_up_no_session_and_revives_none() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
    page_says(&server, "nobody", PageSight::Hidden);
    let refused = server.start("Main", request("LOOK", "nobody", None)).expect_err("no mount set it up");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
}

#[test]
fn edge_a_request_inside_the_expiry_restarts_its_quiet_time() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(LONG_EXPIRY));
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let gap = std::time::Duration::from_secs(1);
    std::thread::sleep(gap);
    done(server.start("Main", request("SET", "tab-a", Some("again"))).unwrap());
    // The first request is now a whole expiry old and the second is not: only a restarted quiet time keeps the session.
    server.kernel().set_unconnected_session_expiry(Some(gap));
    server.tick_pass(1000);
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("again"));
}

#[test]
fn edge_a_parked_request_keeps_its_unconnected_session_past_the_expiry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    past_the_expiry(&server);
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()), "a running request keeps its session");
    let replies = requests
        .into_iter()
        .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
        .collect();
    done(server.resume(flight, replies).unwrap());
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()), "its quiet time starts when the request ends");
}

// G-ORBITAL-CORE-366: a session past the expiry kept by a parked request names no wake while that request runs, or the
// kernel's clock re-arms at 0 ms until it ends.
#[test]
fn a_session_past_the_expiry_kept_by_a_parked_request_names_no_wake() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    past_the_expiry(&server);
    assert!(server.kernel().frame_sessions().contains(&"tab-a".to_string()), "control: the running request keeps its session");
    assert_ne!(server.kernel().next_wake_in_ms(server.kernel().monotonic_ms()), Some(0), "the kept session names no wake now");
    let replies = requests
        .into_iter()
        .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
        .collect();
    done(server.resume(flight, replies).unwrap());
}

/// G-ORBITAL-CORE-422: when the clock names 0 ms, the kernel says which source names it, so a host waking at 0 ms again
/// and again can log what holds it.
#[test]
fn a_session_past_its_expiry_and_not_yet_freed_is_named_as_the_zero_wake() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let kernel = server.kernel();
    assert!(
        kernel.zero_wake_sources(kernel.monotonic_ms()).is_empty(),
        "control: a session inside its expiry names no zero wake"
    );
    std::thread::sleep(SHORT_EXPIRY * 2);
    assert_eq!(kernel.next_wake_in_ms(kernel.monotonic_ms()), Some(0));
    let sources = kernel.zero_wake_sources(kernel.monotonic_ms());
    assert!(sources.iter().any(|s| s.contains("session") && s.contains("tab-a")), "the expired session is named: {sources:?}");
}

#[test]
fn edge_an_expired_session_is_revived_by_a_mount_carrying_its_copy() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    server.kernel().set_unconnected_session_expiry(Some(SHORT_EXPIRY));
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    past_the_expiry(&server);
    done(server.start("Main", mount("tab-a", Some("kept"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("kept"));
}

fn mount(client: &str, carried: Option<&str>) -> EventRequest {
    use orbital_core_runtime::effects::response::{LifecycleEvent, MountSeed};
    EventRequest {
        event: "INIT".to_string(),
        client_id: Some(client.to_string()),
        mount: Some(vec![MountSeed { r#trait: "Editor".to_string(), event: LifecycleEvent::Init }]),
        entity_by_trait: carried.map(|name| from_json_value(&json!({ "Editor": { "name": name } })).unwrap()),
        ..Default::default()
    }
}

#[test]
fn exec_dist_9_a_mount_reviving_an_ended_session_keeps_the_carried_copy_and_runs_no_lifecycle_for_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    server.close_session_stream(stream);
    let revived = done(server.start("Main", mount("tab-a", Some("kept"))).unwrap());
    let mut frames = std::collections::BTreeMap::new();
    revived.frames.as_ref().expect("the revived mount is sealed").fold_into(&mut frames);
    let rows = serde_json::to_value(frames).unwrap();
    assert_eq!(rows["Editor"]["name"], json!("kept"), "the carried row is echoed");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("kept"));
}

#[test]
fn exec_dist_9_control_a_mount_reviving_with_no_carried_copy_runs_the_lifecycle_from_defaults() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    server.close_session_stream(stream);
    done(server.start("Main", mount("tab-a", None)).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
}

/// G-CROSS-388 (owner 2026-11-12): a trait the ended session left waiting on a deferred ask never hears its answer, so
/// the mount that revives the session runs its lifecycle event from the restored state.
#[test]
fn exec_dist_9_a_revived_trait_whose_deferred_ask_died_with_its_session_hears_its_lifecycle() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK_LATER", "tab-a", None)).unwrap() else {
        panic!("the keyed call asks the host");
    };
    let deferred = requests.into_iter().map(|p| IoReply { id: p.id, answer: IoAnswer::ServiceDeferred }).collect();
    done(server.resume(flight, deferred).unwrap());
    server.close_session_stream(stream);
    done(server.start("Main", mount("tab-a", Some("kept"))).unwrap());
    assert_eq!(
        name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())),
        json!("fresh"),
        "INIT ran from the restored state, so the chain restarts instead of waiting forever"
    );
}

/// G-CROSS-357: a page's first stream opened and dropped before its first mount, so the session ended holding nothing; the
/// mount's carried copy is the client's own step, not a state this host held, so the lifecycle runs here.
#[test]
fn exec_dist_9_a_mount_reviving_a_session_that_held_no_state_runs_the_lifecycle_for_its_carried_traits() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let stream = server.open_session_stream("tab-a");
    server.close_session_stream(stream);
    done(server.start("Main", mount("tab-a", Some("client-made"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
}

#[test]
fn exec_dist_9_a_request_waiting_for_its_process_keeps_its_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    mount_session(&server, "Main", "tab-b");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("tab-a's unkeyed call parks holding its process");
    };
    let ServerProgress::Queued { ticket } = server.start("Main", request("LOOK", "tab-a", None)).unwrap() else {
        panic!("tab-a's request waits for its process");
    };
    server.close_session_stream(stream);
    let replies = requests
        .into_iter()
        .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
        .collect();
    done(server.resume(flight, replies).unwrap());
    let (ran, progress) = server.next().expect("the process is free");
    assert_eq!(ran, ticket);
    assert_eq!(name_in(&done(progress.expect("the waiting request kept its session"))), json!("app"));
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "freed once its waiting request ended");
}

#[test]
fn exec_tick_4_a_freed_session_releases_the_traits_its_client_mounted() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", mount("tab-a", None)).unwrap());
    assert!(server.kernel().trait_mounted("Editor"));
    assert!(server.close_session_stream(stream));
    assert!(!server.kernel().trait_mounted("Editor"), "the freed session's mounts left with it");
}

#[test]
fn exec_tick_4_control_another_clients_mount_outlives_a_freed_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let stream = server.open_session_stream("tab-a");
    let _other = server.open_session_stream("tab-b");
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", mount("tab-b", None)).unwrap());
    server.close_session_stream(stream);
    assert!(server.kernel().trait_mounted("Editor"), "tab-b still holds it");
}

/// G-ORB-605: a fresh mount carrying the client's state for a trait it does not restore runs that trait's lifecycle
/// from the trait's own state; the carried state is the client's step and never seeds the server (the native shell's
/// twin: `a_reconnect_mount_into_a_session_that_held_no_state_runs_init_over_the_carried_frame`).
#[test]
fn exec_dist_9_a_fresh_mount_never_seeds_the_carried_state_of_a_trait_it_does_not_restore() {
    use orbital_core_runtime::effects::response::TraitFrom;
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Draft", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }, { "name": "seen", "type": "string" }] },
            "traits": [{ "name": "Editor", "linkedEntity": "Draft",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.name", "fresh"]] },
                        { "from": "busy", "to": "busy", "event": "INIT", "effects": [["set", "@entity.name", "seeded"]] },
                        { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["set", "@entity.seen", "@entity.name"]] },
                        { "from": "busy", "to": "busy", "event": "LOOK", "effects": [["set", "@entity.seen", "@entity.name"]] }
                    ] } }]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let mut carried = mount("tab-a", Some("client-made"));
    carried.traits = Some(vec![TraitFrom { r#trait: "Editor".to_string(), from: "busy".to_string(), event: Some("INIT".to_string()) }]);
    done(server.start("Main", carried).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
}

/// P-057 (G-CROSS-882): `program/inputs { ended }` answers which of the named client sessions the kernel has freed, so a
/// host program can drop what it keeps per client once that client's session is gone.
#[test]
fn exec_dist_9_the_inputs_read_names_the_sessions_the_kernel_freed() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    mount_session(&server, "Main", "tab-b");
    let stream = server.open_session_stream("tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert!(server.close_session_stream(stream));
    let _held = server.open_session_stream("tab-b");
    done(server.start("Main", request("SET", "tab-b", Some("cli"))).unwrap());
    let read = done(server.start("Main", request("READ_ENDED", "tab-b", None)).unwrap());
    assert_eq!(name_in(&read), json!("tab-a"), "only the freed session is named; the live one (control) is not");
}

/// G-CROSS-706: a request but a mount naming a session this kernel never admitted (a tab left open across a restart) is
/// refused as an ended session's request is, and makes nothing for it.
#[test]
fn g_cross_706_a_request_but_a_mount_for_a_session_this_kernel_never_saw_is_refused_and_makes_nothing() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let views = server.kernel().view_records_held();
    let refused = server.start("Main", request("SET", "tab-a", Some("app"))).expect_err("a never-seen session refuses a request");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "the refused request made a frame");
    assert_eq!(server.kernel().view_records_held(), views, "the refused request made a view record");
    assert!(!server.kernel().trait_mounted("Editor"), "the refused request mounted a trait");
}

#[test]
fn g_cross_706_control_a_mount_sets_up_a_fresh_session_and_a_request_then_runs() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

#[test]
fn g_cross_706_a_live_stream_alone_does_not_set_up_a_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let _stream = server.open_session_stream("tab-a");
    let refused = server.start("Main", request("SET", "tab-a", Some("app"))).expect_err("a reopened stream is no mount");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()));
}

#[test]
fn g_cross_706_control_a_stream_opened_before_the_first_mount_keeps_the_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let _stream = server.open_session_stream("tab-a");
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

#[test]
fn g_cross_706_control_a_request_naming_no_client_still_runs() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let mut programs = request("SET", "tab-a", Some("app"));
    programs.client_id = None;
    let response = done(server.start("Main", programs).unwrap());
    assert!(response.success, "{:?}", response.error);
}

#[test]
fn g_cross_706_control_a_mounted_live_session_still_runs_a_request() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

#[test]
fn g_cross_706_control_a_session_freed_by_its_host_keeps_refusing_until_a_mount() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", mount("tab-a", None)).unwrap());
    server.kernel().free_session("tab-a");
    let refused = server.start("Main", request("LOOK", "tab-a", None)).expect_err("an ended session refuses a request");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
    done(server.start("Main", mount("tab-a", Some("kept"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("kept"));
}

#[test]
fn g_cross_706_edge_another_clients_mount_sets_up_only_its_own_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", mount("tab-b", None)).unwrap());
    let refused = server.start("Main", request("SET", "tab-a", Some("app"))).expect_err("tab-b's mount is not tab-a's");
    assert!(refused.code == "SESSION_ENDED", "{refused}");
}

/// G-CROSS-706 (owner 2026-12-01): a never-seen session's request is refused every time until a mount sets it up.
#[test]
fn g_cross_706_a_never_seen_session_keeps_refusing_until_a_mount_sets_it_up() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    for event in ["SET", "LOOK"] {
        let refused = server.start("Main", request(event, "tab-a", Some("app"))).expect_err("a never-seen session refuses a request");
        assert!(refused.code == "SESSION_ENDED", "{refused}");
    }
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "a refused request made a frame");
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

/// A lone lifecycle event (no mount batch) is a mount by the one test the mount ledger uses (EXEC-TICK-6), so it sets a
/// fresh session up and records the trait it targets.
#[test]
fn g_cross_706_a_lone_lifecycle_event_sets_a_fresh_session_up() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", request("INIT", "tab-a", None)).unwrap());
    assert!(server.kernel().trait_mounted("Editor"), "the lifecycle event mounted its trait");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
}

fn paged_schema() -> OrbitalSchema {
    let mut paged = schema_json();
    paged["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Editor" }] }]);
    from_json_value(&paged).unwrap()
}

/// An empty mount batch that names a route sets a fresh session up and seeds nothing; the page it opened is held all the
/// same (EXEC-TICK-6).
#[test]
fn g_cross_706_an_empty_route_mount_sets_a_fresh_session_up() {
    let server = EmbeddedServer::new(paged_schema(), crate::support::SCHEDULER).unwrap();
    let route_mount = EventRequest { event: "$MOUNT".to_string(), client_id: Some("tab-a".to_string()), mount: Some(Vec::new()), route: Some("/".to_string()), ..Default::default() };
    done(server.start("Main", route_mount).unwrap());
    assert!(server.kernel().trait_mounted("Editor"), "the opened page's trait is held");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

/// Control: an empty mount naming no route sets the session up too (the tests' `mount_session`).
#[test]
fn g_cross_706_control_an_empty_mount_naming_no_route_sets_a_fresh_session_up() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("app"));
}

/// Admission runs before the mount ledger records: a refused request for a never-seen session leaves no entry.
#[test]
fn g_cross_706_a_refused_request_for_a_never_seen_session_leaves_no_mount_ledger_entry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.start("Main", request("LOOK", "tab-a", None)).expect_err("refused");
    assert!(!server.kernel().trait_mounted("Editor"), "the refused request left a mount-ledger entry");
}

/// The same for an ended session: once its end released its mounts, a refused request records none again.
#[test]
fn g_cross_706_a_refused_request_for_an_ended_session_leaves_no_mount_ledger_entry() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", mount("tab-a", None)).unwrap());
    assert!(server.kernel().trait_mounted("Editor"), "control: the mount recorded its trait");
    server.kernel().free_session("tab-a");
    assert!(!server.kernel().trait_mounted("Editor"), "control: the end released it");
    server.start("Main", request("LOOK", "tab-a", None)).expect_err("an ended session refuses a request");
    assert!(!server.kernel().trait_mounted("Editor"), "the refused request left a mount-ledger entry");
}

/// A lone lifecycle event into an ended session is a mount, so it revives the session as a mount batch does.
#[test]
fn g_cross_706_a_lone_lifecycle_event_revives_an_ended_session() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    done(server.start("Main", mount("tab-a", None)).unwrap());
    server.kernel().free_session("tab-a");
    done(server.start("Main", request("INIT", "tab-a", None)).unwrap());
    assert!(server.kernel().trait_mounted("Editor"));
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
}

/// G-CROSS-686: each routine way a session ends on the embedded server.
#[derive(Clone, Copy, Debug)]
enum Ending {
    HostFree,
    StreamDropped,
    LastRequestEnded,
    UnconnectedExpiry,
}

fn answered(requests: Vec<orbital_core_runtime::resumable::PendingRequest>) -> Vec<IoReply> {
    requests.into_iter().map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) }).collect()
}

fn mounted_name(response: &EventResponse) -> serde_json::Value {
    let mut frames = std::collections::BTreeMap::new();
    response.frames.as_ref().expect("the mount answers its frames").fold_into(&mut frames);
    serde_json::to_value(frames).unwrap()["Editor"]["name"].clone()
}

/// tab-b mounted on its open stream with `cli` set, then tab-a mounted with `app` set (on a stream of its own unless it
/// is to expire unconnected) and ended by `ending`. Answers tab-b's stream, which the caller keeps open.
fn tab_a_ended_beside_tab_b(server: &EmbeddedServer, ending: Option<Ending>) -> u64 {
    let b_stream = server.open_session_stream("tab-b");
    done(server.start("Main", mount("tab-b", None)).unwrap());
    done(server.start("Main", request("SET", "tab-b", Some("cli"))).unwrap());
    let a_stream = (!matches!(ending, Some(Ending::UnconnectedExpiry))).then(|| server.open_session_stream("tab-a"));
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    match ending {
        None => {}
        Some(Ending::HostFree) => server.kernel().free_session("tab-a"),
        Some(Ending::StreamDropped) => assert!(server.close_session_stream(a_stream.expect("tab-a's stream"))),
        Some(Ending::LastRequestEnded) => {
            let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
                panic!("the unkeyed call parks its dispatch");
            };
            assert!(server.close_session_stream(a_stream.expect("tab-a's stream")));
            assert!(!server.kernel().session_ended("tab-a"), "a session serving a request was ended");
            done(server.resume(flight, answered(requests)).unwrap());
        }
        Some(Ending::UnconnectedExpiry) => {
            server.kernel().set_unconnected_session_expiry(Some(std::time::Duration::ZERO));
            server.tick_pass(0);
        }
    }
    if let Some(ending) = ending {
        assert!(server.kernel().session_ended("tab-a"), "{ending:?} did not end tab-a");
        assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "{ending:?} left tab-a's frame");
    }
    b_stream
}

/// After `ending`, tab-a's request is refused and leaves nothing waiting, its reconnecting mount runs INIT and is answered
/// with its frame, and both tabs are served after it.
fn tab_a_reconnects_and_tab_b_is_served(ending: Option<Ending>) {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let _b_stream = tab_a_ended_beside_tab_b(&server, ending);
    let first = server.start("Main", request("LOOK", "tab-a", None));
    match ending {
        Some(ending) => {
            let refused = first.expect_err("a request to the ended tab-a is refused");
            assert!(refused.code == "SESSION_ENDED", "{ending:?}: {refused}");
        }
        None => assert_eq!(name_in(&done(first.unwrap())), json!("app")),
    }
    assert_eq!(server.in_flight(), 0, "{ending:?}: tab-a's request left a dispatch waiting");
    assert!(server.next().is_none(), "{ending:?}: tab-a's request left work queued");
    let _a_stream = server.open_session_stream("tab-a");
    let mounted = done(server.start("Main", mount("tab-a", None)).unwrap());
    assert!(mounted.success, "{ending:?}: {:?}", mounted.error);
    assert_eq!(mounted_name(&mounted), json!("fresh"), "{ending:?}: the reconnecting mount's INIT did not run or its frame was not answered");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"), "{ending:?}");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-b", None)).unwrap())), json!("cli"), "{ending:?}: tab-b was not served");
}

#[test]
fn g_cross_686_a_tab_its_host_freed_reconnects_and_another_tab_is_still_served() {
    tab_a_reconnects_and_tab_b_is_served(Some(Ending::HostFree));
}

#[test]
fn g_cross_686_a_tab_whose_stream_dropped_reconnects_and_another_tab_is_still_served() {
    tab_a_reconnects_and_tab_b_is_served(Some(Ending::StreamDropped));
}

#[test]
fn g_cross_686_a_tab_freed_when_its_last_request_ended_reconnects_and_another_tab_is_still_served() {
    tab_a_reconnects_and_tab_b_is_served(Some(Ending::LastRequestEnded));
}

#[test]
fn g_cross_686_a_tab_expired_unconnected_reconnects_and_another_tab_is_still_served() {
    tab_a_reconnects_and_tab_b_is_served(Some(Ending::UnconnectedExpiry));
}

#[test]
fn g_cross_686_control_a_tab_never_freed_is_served_mounts_again_and_another_tab_is_served() {
    tab_a_reconnects_and_tab_b_is_served(None);
}

/// G-CROSS-686, EXEC-CONC-9a: a host's free of tab-a while tab-a's dispatch is parked holding its process drops that
/// dispatch with the hold: tab-a's queued request is refused, tab-b's request is served at once without waiting for
/// tab-a's answer (tab-b is another process), the host's late answer to the dropped dispatch is refused and re-creates
/// nothing, and tab-a's reconnecting mount runs.
#[test]
fn g_cross_686_a_tab_freed_while_its_dispatch_holds_its_process_drops_it_and_the_other_tab_is_answered() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let _b_stream = tab_a_ended_beside_tab_b(&server, None);
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("tab-a's unkeyed call parks holding its process");
    };
    let ServerProgress::Queued { ticket: a_look } = server.start("Main", request("LOOK", "tab-a", None)).unwrap() else {
        panic!("tab-a's request waits for its process");
    };
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-b", None)).unwrap())), json!("cli"), "tab-b waited for tab-a's parked dispatch");
    server.kernel().free_session("tab-a");
    let (ran, a_refused) = server.next().expect("the ended tab-a's parked dispatch still holds its process");
    assert_eq!(ran, a_look);
    let a_refused = a_refused.expect_err("tab-a's queued request ran in its ended session");
    assert!(a_refused.code == "SESSION_ENDED", "{a_refused}");
    let late = server.resume(flight, answered(requests)).expect_err("the dropped dispatch's waiter was not answered with an error");
    assert!(late.code == "DISPATCH_ENDED", "{late}");
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "the dropped dispatch re-created tab-a's frame");
    assert_eq!(server.in_flight(), 0);
    let _a_stream = server.open_session_stream("tab-a");
    assert_eq!(mounted_name(&done(server.start("Main", mount("tab-a", None)).unwrap())), json!("fresh"));
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
    done(server.start("Main", request("SET", "tab-b", Some("again"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-b", None)).unwrap())), json!("again"), "tab-b was not served after tab-a's reconnect");
}

/// Control: with no free, tab-a's parked dispatch keeps its process until its answer, and tab-b is served meanwhile; then
/// tab-a's queued request runs.
#[test]
fn g_cross_686_control_a_parked_dispatch_of_a_live_tab_keeps_its_process_until_answered() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let _b_stream = tab_a_ended_beside_tab_b(&server, None);
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("tab-a's unkeyed call parks holding its process");
    };
    let ServerProgress::Queued { ticket: a_look } = server.start("Main", request("LOOK", "tab-a", None)).unwrap() else {
        panic!("tab-a's request waits for its process");
    };
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-b", None)).unwrap())), json!("cli"), "tab-b waited for tab-a's parked dispatch");
    assert!(server.next().is_none(), "a request of tab-a started while its own dispatch was parked");
    done(server.resume(flight, answered(requests)).unwrap());
    let (ran, a_served) = server.next().expect("tab-a's queued request");
    assert_eq!((ran, name_in(&done(a_served.unwrap()))), (a_look, json!("app")));
}

/// A mount queued behind its process's parked dispatch when its session ended revives the session when it starts, and its
/// mount is recorded again, since the end released the one recorded when it arrived (EXEC-DIST-9, EXEC-TICK-4).
#[test]
fn g_cross_686_a_mount_queued_before_its_session_ended_revives_it_when_it_starts() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-b");
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("tab-a's unkeyed call parks holding its process");
    };
    // The first mount runs in the session's own process and waits there for Editor, which its call parked: the second one
    // waits in that process's mailbox.
    let ServerProgress::Queued { ticket: running } = server.start("Main", mount("tab-a", None)).unwrap() else {
        panic!("tab-a's first mount waits for Editor");
    };
    let ServerProgress::Queued { ticket } = server.start("Main", mount("tab-a", None)).unwrap() else {
        panic!("tab-a's second mount waits for its process");
    };
    server.kernel().free_session("tab-a");
    assert!(server.resume(flight, answered(requests)).is_err(), "the dropped dispatch's late answer was not refused");
    let (dropped, refused) = server.next().expect("the mount that was running");
    assert_eq!(dropped, running);
    assert!(refused.is_err(), "a mount already running when its session ended goes with it");
    // The end ran first and the queued mount after it, both in the kernel once the hold was dropped (P-058 W19b-3): the
    // mount finds the name the end cleared ("fresh", not "app").
    let (ran, mounted) = server.next().expect("tab-a's queued mount");
    assert_eq!(ran, ticket);
    assert_eq!(mounted_name(&done(mounted.expect("the queued mount revives its ended session"))), json!("fresh"));
    assert!(!server.kernel().session_ended("tab-a"), "the queued mount did not revive tab-a");
    assert!(server.kernel().trait_mounted("Editor"), "the reviving mount was not recorded");
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("fresh"));
    assert!(done(server.start("Main", request("LOOK", "tab-b", None)).unwrap()).success, "tab-b was not served");
}

/// Control: a mount queued behind its process's parked dispatch for a live session starts as it was admitted.
#[test]
fn g_cross_686_control_a_mount_queued_for_a_live_session_starts_as_admitted() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-b");
    done(server.start("Main", mount("tab-a", None)).unwrap());
    done(server.start("Main", request("SET", "tab-a", Some("app"))).unwrap());
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-a", None)).unwrap() else {
        panic!("tab-a's unkeyed call parks holding its process");
    };
    let ServerProgress::Queued { ticket } = server.start("Main", mount("tab-a", None)).unwrap() else {
        panic!("tab-a's mount waits for its process");
    };
    done(server.resume(flight, answered(requests)).unwrap());
    let (ran, mounted) = server.next().expect("tab-a's queued mount");
    assert_eq!(ran, ticket);
    assert_eq!(mounted_name(&done(mounted.unwrap())), json!("fresh"));
    assert!(server.kernel().trait_mounted("Editor"));
}

/// EXEC-CONC-2, one scheduler: the rest of a dispatch parked on a host answer is a process ready to run, and it runs before
/// a request that has not started, whichever arrived first. tab-b's parked dispatch holds its process, a request of tab-b
/// queues behind it, then tab-b's keyed answer arrives.
#[test]
fn exec_conc_2_a_resume_runs_before_a_later_start() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-b");
    let ServerProgress::Await { flight: keyed, requests: keyed_requests } = server.start("Main", request("ASK_LATER", "tab-b", None)).unwrap() else {
        panic!("the keyed call asks the host");
    };
    let ServerProgress::Await { flight: holder, requests: holder_requests } = server.start("Main", request("ASK", "tab-b", None)).unwrap() else {
        panic!("tab-b's unkeyed call parks holding its process");
    };
    let ServerProgress::Queued { ticket: start } = server.start("Main", request("LOOK", "tab-b", None)).unwrap() else {
        panic!("the request waits for its process");
    };
    let deferred = keyed_requests.into_iter().map(|p| IoReply { id: p.id, answer: IoAnswer::ServiceDeferred }).collect();
    let ServerProgress::Queued { ticket: resume } = server.resume(keyed, deferred).unwrap() else {
        panic!("the keyed answer waits for its process");
    };
    done(server.resume(holder, answered(holder_requests)).unwrap());
    let (ran, first) = server.next().expect("the resume waits");
    assert_eq!(ran, resume, "the later start ran before the resume of a parked dispatch");
    done(first.unwrap());
    let (ran, second) = server.next().expect("the start waits");
    assert_eq!(ran, start);
    done(second.unwrap());
    assert!(server.next().is_none());
}

/// Control: two starts queued behind their process's parked dispatch run in arrival order.
#[test]
fn exec_conc_2_control_two_starts_run_in_arrival_order() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-b");
    let ServerProgress::Await { flight, requests } = server.start("Main", request("ASK", "tab-b", None)).unwrap() else {
        panic!("tab-b's unkeyed call parks holding its process");
    };
    let ServerProgress::Queued { ticket: first } = server.start("Main", request("LOOK", "tab-b", None)).unwrap() else {
        panic!("the request waits for its process");
    };
    let ServerProgress::Queued { ticket: second } = server.start("Main", request("LOOK", "tab-b", None)).unwrap() else {
        panic!("the request waits for its process");
    };
    done(server.resume(flight, answered(requests)).unwrap());
    assert_eq!(server.next().map(|(ticket, _)| ticket), Some(first));
    assert_eq!(server.next().map(|(ticket, _)| ticket), Some(second));
}

fn crossing_schema() -> OrbitalSchema {
    crossing_schema_calling(json!([["call-service", "svc", "work", {}]]))
}

fn crossing_schema_calling(line_effects: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({ "name": "crossings", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "sent" }], "transitions": [
                  { "from": "idle", "to": "sent", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": [
                  { "from": "idle", "to": "done", "event": "WORK", "effects": line_effects }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// S8: a dispatch whose crossing reaches a row that asks the host without a key is parked on that ask; the host gets
/// `Await` with the row's requests, and its answer ends the dispatch whole. Never the internal self-wait error of a drain
/// that goes idle while a process waits on the host.
#[test]
fn exec_conc_2_a_crossing_whose_callee_asks_the_host_hands_the_host_its_requests() {
    let server = EmbeddedServer::new(crossing_schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Work", "tab-a");
    let go = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Desk".to_string()),
        client_id: Some("tab-a".to_string()),
        payload: Some(from_json_value(&json!({ "key": "k1" })).unwrap()),
        ..Default::default()
    };
    let ServerProgress::Await { flight, requests } = server.start("Work", go).expect("the callee's ask is not a self-wait error") else {
        panic!("the row's unkeyed call asks the host");
    };
    assert_eq!(requests.len(), 1, "the host is handed the row's one request");
    let ServerProgress::Done(response) = server.resume(flight, answered(requests)).unwrap() else {
        panic!("the answer ends the dispatch");
    };
    assert!(response.success);
    assert_eq!(server.kernel().program_turn().get_state("Line", Some("k1")).map(|state| state.current_state).as_deref(), Some("done"));
}

/// Control: a crossing whose callee asks the host nothing ends in the one `start`.
#[test]
fn exec_conc_2_control_a_crossing_whose_callee_asks_nothing_completes_in_one_start() {
    let server = EmbeddedServer::new(crossing_schema_calling(json!([])), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Work", "tab-a");
    let go = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Desk".to_string()),
        client_id: Some("tab-a".to_string()),
        payload: Some(from_json_value(&json!({ "key": "k1" })).unwrap()),
        ..Default::default()
    };
    let ServerProgress::Done(response) = server.start("Work", go).unwrap() else {
        panic!("a callee that asks nothing ends the dispatch in one start");
    };
    assert!(response.success);
    assert_eq!(server.kernel().program_turn().get_state("Line", Some("k1")).map(|state| state.current_state).as_deref(), Some("done"));
}

fn drafts_ref() -> orbital_core_base::row_set::RowSetRef {
    from_json_value(&json!({
        "entityType": "Draft", "ids": [], "total": 0,
        "query": { "filter": { "kind": "compare", "field": "name", "op": "==", "value": "x" } }
    }))
    .unwrap()
}

#[test]
fn exec_dist_19_a_row_resolve_for_an_ended_session_is_refused_session_ended_409() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    assert!(server.close_session_stream(stream));
    let refused = server.resolve_rows(&drafts_ref(), Some("tab-a")).expect_err("an ended session refuses a row resolve");
    assert!((refused.code, refused.status) == ("SESSION_ENDED", 409), "{refused}");
}

#[test]
fn exec_dist_19_control_a_row_resolve_for_a_live_session_is_answered() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let _stream = server.open_session_stream("tab-a");
    assert!(server.resolve_rows(&drafts_ref(), Some("tab-a")).is_ok());
}

#[test]
fn exec_dist_19_a_reserved_client_id_is_refused_invalid_request_400() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let refused = server.start("Main", request("LOOK", "$program", None)).expect_err("the program session is no client's");
    assert!((refused.code, refused.status) == ("INVALID_REQUEST", 400), "{refused}");
    let refused = server.resolve_rows(&drafts_ref(), Some("$program")).expect_err("the program session is no client's");
    assert!((refused.code, refused.status) == ("INVALID_REQUEST", 400), "{refused}");
}

/// A page trait the client mounts and a stage trait the browser mounts when it moves to a stage client-side: the server
/// never ran the stage trait's lifecycle in the session.
fn staged() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Launch",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "status", "type": "string" }] },
            "traits": [
                { "name": "Frame", "linkedEntity": "View", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] } },
                { "name": "Catalog", "linkedEntity": "View", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "loading" }],
                    "transitions": [{ "from": "idle", "to": "loading", "event": "OPEN", "effects": [["set", "@entity.status", "loading"]] }] } }
            ]
        }]
    }))
    .unwrap()
}

fn staged_session(client: &str) -> EmbeddedServer {
    let server = EmbeddedServer::new(staged(), crate::support::SCHEDULER).unwrap();
    let page = EventRequest {
        event: "INIT".to_string(),
        client_id: Some(client.to_string()),
        mount: Some(vec![from_json_value(&json!({ "trait": "Frame", "event": "INIT" })).unwrap()]),
        ..Default::default()
    };
    done(server.start("Launch", page).unwrap());
    server
}

fn load(client: &str, target: &str, mount: Option<Vec<orbital_core_runtime::effects::response::MountSeed>>) -> EventRequest {
    EventRequest { event: "OPEN".to_string(), target_trait: Some(target.to_string()), client_id: Some(client.to_string()), mount, ..Default::default() }
}

// The door std-http-dispatch passes an absent mount as `[]`: on a request naming an event that is no lifecycle event it
// mounts nothing, and the event still reaches the trait it names in the viewer's session.
#[test]
fn exec_dist_9_a_targeted_event_for_a_stage_trait_the_client_entered_steps_it_through_the_empty_mount_its_door_passes() {
    let server = staged_session("tab-a");
    let answer = done(server.start("Launch", load("tab-a", "Catalog", Some(Vec::new()))).unwrap());
    assert!(answer.transitioned, "the event was dropped: {answer:?}");
    assert_eq!(answer.states.get("Catalog").map(String::as_str), Some("loading"), "{answer:?}");
}

#[test]
fn exec_dist_9_control_a_targeted_event_for_a_stage_trait_with_no_mount_steps_it() {
    let server = staged_session("tab-a");
    let answer = done(server.start("Launch", load("tab-a", "Catalog", None)).unwrap());
    assert_eq!(answer.states.get("Catalog").map(String::as_str), Some("loading"), "{answer:?}");
}

// An event addressed to a trait the program does not declare is refused by name, whatever mount list rides with it,
// never answered as a success that ran nothing.
#[test]
fn exec_dist_9_an_event_to_a_trait_no_orbital_declares_is_refused_by_name_never_a_silent_success() {
    let server = staged_session("tab-a");
    for mount in [Some(Vec::new()), None] {
        let refused = match server.start("Launch", load("tab-a", "Nope", mount.clone())) {
            Err(refused) => refused,
            Ok(ServerProgress::Await { requests, .. }) => panic!("mount {mount:?}: an undeclared trait asked the host {requests:?}"),
            Ok(other) => panic!("mount {mount:?}: an undeclared trait was answered {:?}", matches!(other, ServerProgress::Done(_)).then(|| done(other))),
        };
        assert!(refused.message.contains("Nope"), "mount {mount:?}: {refused}");
    }
}

#[test]
fn exec_dist_9_control_an_empty_mount_on_a_lifecycle_event_is_still_a_mount_of_no_traits() {
    let server = staged_session("tab-a");
    let mount = EventRequest { event: "$MOUNT".to_string(), client_id: Some("tab-a".to_string()), mount: Some(Vec::new()), ..Default::default() };
    let answer = done(server.start("Launch", mount).unwrap());
    assert!(!answer.transitioned && answer.states.get("Catalog").is_none(), "a mount of no traits stepped something: {answer:?}");
}

// G-CROSS-959: a route's empty mount is a client's to send, and excuses no tick that rides with it.
#[test]
fn attack_a_tick_riding_on_a_routes_empty_mount_is_refused_at_the_clients_door() {
    let server = staged_session("tab-a");
    let run_tick = Some(orbital_core_runtime::effects::RunTick { trait_name: "Catalog".to_string(), tick: "beat".to_string() });
    let mount = |run_tick| EventRequest { client_id: Some("tab-a".to_string()), route: Some("/".to_string()), mount: Some(Vec::new()), run_tick, ..Default::default() };
    assert!(!done(server.start_client("Launch", mount(run_tick)).unwrap()).success);
    assert!(done(server.start_client("Launch", mount(None)).unwrap()).success, "control: the mount alone is admitted");
}

/// A server dropped while a dispatch is parked on a host ask frees its kernel and the rows under it: the parked turn must
/// not keep the kernel that holds the parked turn alive (G-CROSS-632).
fn store_outlives_a_server_dropped(parked: bool) -> bool {
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let held = Arc::downgrade(&store);
    let server = EmbeddedServer::with_source(schema(), store, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    mount_session(&server, "Main", "tab-a");
    let asked = if parked { "ASK" } else { "LOOK" };
    let progress = server.start("Main", request(asked, "tab-a", None)).unwrap();
    assert_eq!(matches!(progress, ServerProgress::Await { .. }), parked, "the dispatch is parked on the host exactly when it asks");
    drop((progress, server));
    held.upgrade().is_some()
}

#[test]
fn g_cross_632_a_server_dropped_with_a_dispatch_parked_on_the_host_frees_its_kernel() {
    assert!(!store_outlives_a_server_dropped(true), "the parked turn kept the closed server's kernel alive");
}

#[test]
fn g_cross_632_control_a_server_dropped_with_nothing_parked_frees_its_kernel() {
    assert!(!store_outlives_a_server_dropped(false));
}

/// K4 (G-ORBITAL-CORE-081): an ended mark is bounded by the host's expiry and the revive holds inside it. A mount inside the
/// window revives with the carried copy; once the expiry prunes the mark, the same mount sets the session up fresh.
#[test]
fn k4_a_mount_inside_the_ended_expiry_revives_and_one_past_it_sets_the_session_up_fresh() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    for client in ["tab-a", "tab-b"] {
        mount_session(&server, "Main", client);
        let stream = server.open_session_stream(client);
        done(server.start("Main", request("SET", client, Some("app"))).unwrap());
        server.close_session_stream(stream);
        assert!(server.kernel().session_ended(client), "{client} ended with its stream");
    }
    done(server.start("Main", mount("tab-a", Some("kept"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-a", None)).unwrap())), json!("kept"), "the mount inside the window did not revive");
    server.kernel().set_ended_session_expiry(Some(std::time::Duration::ZERO));
    assert!(!server.kernel().session_ended("tab-b"), "the expiry did not prune the ended mark");
    done(server.start("Main", mount("tab-b", Some("kept"))).unwrap());
    assert_eq!(name_in(&done(server.start("Main", request("LOOK", "tab-b", None)).unwrap())), json!("fresh"), "a mount past the expiry revived a pruned session");
}

/// EXEC-DIST-20: a session's end is delivered once, as `$SESSION_FREED { clientId }`, to a program-wide trait that listens.
fn presence_schema() -> OrbitalSchema {
    let mut program = schema_json();
    let orbital = &mut program["orbitals"][0];
    orbital["traits"].as_array_mut().unwrap().push(json!({ "name": "Presence", "linkedEntity": "Draft",
        "listens": [{ "event": "$SESSION_FREED", "triggers": "GONE" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GONE", "effects": [["set", "@entity.seen", "@payload.clientId"], ["set", "@entity.who", "@payload.userId"]] }] } }));
    orbital["pages"] = json!([{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Presence" }] }]);
    from_json_value(&program).unwrap()
}

/// The embedded host runs the program's mailbox in its next turn (as `settle` does for `$PROC_DOWN`): the caller pumps one mount first.
fn presence_seen(server: &EmbeddedServer) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let seen = serde_json::to_value(&server.kernel().program_turn().snapshot_trait("Presence", None).entity).unwrap()["seen"].clone();
        if !seen.is_null() || std::time::Instant::now() > deadline {
            return seen;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The state of `Presence`'s row `tab-a` after that tab ends, `Presence` on a route page and keyed by the ended tab.
fn route_presence_after_an_end(per: bool) -> String {
    let mut program = schema_json();
    let orbital = &mut program["orbitals"][0];
    let mut listen = json!({ "event": "$SESSION_FREED", "triggers": "GONE" });
    if per {
        listen["key"] = json!("@payload.clientId");
    }
    orbital["traits"].as_array_mut().unwrap().push(json!({ "name": "Presence", "linkedEntity": "Draft", "listens": [listen],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "gone" }],
            "transitions": [{ "from": "idle", "to": "gone", "event": "GONE" }] } }));
    orbital["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Presence" }] }]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    assert!(server.close_session_stream(stream));
    mount_session(&server, "Main", "tab-z");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let state = server.get_state("Presence", Some("tab-a"));
        if state == "gone" || std::time::Instant::now() > deadline {
            return state;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn exec_dist_20_a_route_pages_shared_row_hears_a_sessions_end() {
    assert_eq!(route_presence_after_an_end(true), "gone");
}

#[test]
fn exec_dist_20_control_a_route_trait_with_one_instance_per_session_hears_nothing() {
    assert_ne!(route_presence_after_an_end(false), "gone");
}

#[test]
fn exec_dist_20_a_sessions_end_tells_a_listening_program_trait_the_client_id() {
    let server = EmbeddedServer::new(presence_schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let stream = server.open_session_stream("tab-a");
    assert!(server.close_session_stream(stream));
    mount_session(&server, "Main", "tab-z");
    assert_eq!(presence_seen(&server), json!("tab-a"));
}

#[test]
fn exec_dist_20_control_a_session_with_an_open_stream_is_not_announced() {
    let server = EmbeddedServer::new(presence_schema(), crate::support::SCHEDULER).unwrap();
    mount_session(&server, "Main", "tab-a");
    let _stream = server.open_session_stream("tab-a");
    mount_session(&server, "Main", "tab-b");
    server.kernel().free_session("tab-b");
    mount_session(&server, "Main", "tab-z");
    assert_eq!(presence_seen(&server), json!("tab-b"), "only the freed session is named; the live tab-a (control) is not");
}

fn presence_who(server: &EmbeddedServer) -> serde_json::Value {
    serde_json::to_value(&server.kernel().program_turn().snapshot_trait("Presence", None).entity).unwrap()["who"].clone()
}

#[test]
fn exec_dist_20_the_payload_carries_the_signed_in_members_id() {
    let server = EmbeddedServer::new(presence_schema(), crate::support::SCHEDULER).unwrap();
    crate::support::identity::enable(server.kernel(), &[]);
    crate::support::identity::sign_in_server(&server, "tab-a", "u1", json!({}));
    server.kernel().free_session("tab-a");
    mount_session(&server, "Main", "tab-z");
    assert_eq!(presence_seen(&server), json!("tab-a"));
    assert_eq!(presence_who(&server), json!("u1"));
}

#[test]
fn exec_dist_20_control_a_session_with_no_signed_in_member_carries_no_user_id() {
    let server = EmbeddedServer::new(presence_schema(), crate::support::SCHEDULER).unwrap();
    crate::support::identity::enable(server.kernel(), &[]);
    mount_session(&server, "Main", "tab-a");
    server.kernel().free_session("tab-a");
    mount_session(&server, "Main", "tab-z");
    assert_eq!(presence_seen(&server), json!("tab-a"));
    assert!(presence_who(&server).is_null(), "no member signed in: userId is absent");
}
