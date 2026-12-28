// A row-set reference resolved through a host-answered store (the server role): the resolve is a flight whose
// reads (the by-id window, then the re-count) are requests the host answers. The same `@read` re-check and
// re-count as `RuntimeKernel::resolve_rows`; twin of row_set_delivery.rs' `resolve_rows_*` on a directly readable
// store, and of `almadar-runtime/test/kernel-host-resolve-rows.test.ts` on the JS host.

use orbital_core_base::json_value::{from_json_str, from_json_value};
use crate::support::identity;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress, ServerResolve};
use orbital_core_runtime::resumable::{BlockingHost, IoAnswer, IoReply, IoRequest};
use {orbital_core_runtime::row_query::{row_id, QueryCapabilities, RowPage}, orbital_core_base::row_set::RowSetRef};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};

fn v(j: &Json) -> Value {
    from_json_value(&j).expect("a value")
}

fn schema() -> OrbitalSchema {
    from_json_value(&schema_json()).unwrap()
}

fn schema_json() -> Json {
    json!({
        "name": "rsr",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": {
                "name": "Ticket", "persistence": "persistent",
                "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "status", "type": "string" },
                    { "name": "score", "type": "number" },
                    { "name": "owner", "type": "string" }
                ],
                "read_policy": ["=", ["object/get", "@entity", "owner"], "@user.id"]
            },
            "traits": [{
                "name": "Tickets", "linkedEntity": "Ticket",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "NOOP" }]
                }
            }]
        }]
    })
}

fn store() -> InMemoryEntityCache {
    let cache = InMemoryEntityCache::new();
    for row in [
        json!({ "id": "t1", "status": "open", "score": 3, "owner": "u1" }),
        json!({ "id": "t2", "status": "open", "score": 9, "owner": "u1" }),
        json!({ "id": "t3", "status": "open", "score": 5, "owner": "u1" }),
        json!({ "id": "t4", "status": "closed", "score": 1, "owner": "u1" }),
        json!({ "id": "t5", "status": "open", "score": 8, "owner": "u1" }),
        json!({ "id": "t6", "status": "open", "score": 7, "owner": "u2" }),
    ] {
        cache.write("Ticket", row["id"].as_str().unwrap(), &v(&row)).unwrap();
    }
    cache
}

fn reference(total_mode: Option<&str>) -> RowSetRef {
    let mut query = json!({
        "policy": { "kind": "compare", "field": "owner", "op": "==", "value": "u1" },
        "filter": { "kind": "compare", "field": "status", "op": "==", "value": "open" },
        "order": { "field": "score", "direction": "desc" },
        "limit": 2
    });
    if let Some(mode) = total_mode {
        query["total"] = json!(mode);
    }
    from_json_value(&json!({ "entityType": "Ticket", "ids": ["t2", "t5"], "total": 4, "query": query })).unwrap()
}

fn server() -> EmbeddedServer {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.kernel().set_query_capabilities("Ticket", QueryCapabilities::full());
    server
}

/// Resolves `reference` for `viewer`, answering every request from `store`; the requests it made come back too.
fn resolve(server: &EmbeddedServer, store: &InMemoryEntityCache, reference: &RowSetRef, viewer: &str) -> (RowPage, Vec<IoRequest>) {
    let mut log = Vec::new();
    identity::enable(server.kernel(), &[]);
    identity::sign_in_server(server, viewer, viewer, json!({}));
    let mut progress = server.resolve_rows(reference, Some(viewer)).unwrap();
    loop {
        match progress {
            ServerResolve::Done(page) => return (page, log),
            ServerResolve::Await { flight, requests } => {
                assert!(log.len() < 8, "the flight does not settle: {log:?}");
                if requests.is_empty() {
                    let (landed, wait) = std::sync::mpsc::channel();
                    assert!(server.when_resolve_ready(flight, Box::new(move || { let _ = landed.send(()); })));
                    wait.recv().unwrap();
                }
                let replies = requests
                    .iter()
                    .map(|p| {
                        log.push(p.request.clone());
                        IoReply {
                            id: p.id,
                            answer: BlockingHost { source: store as &dyn EntitySource, service: None, substrate: None }.answer(&p.request),
                        }
                    })
                    .collect();
                progress = server.resume_resolve(flight, replies).unwrap();
            }
        }
    }
}

fn ids(page: &RowPage) -> Vec<String> {
    page.rows.iter().map(row_id).collect()
}

fn queries(log: &[IoRequest]) -> usize {
    log.iter().filter(|r| matches!(r, IoRequest::QueryRows { .. })).count()
}

#[test]
fn control_a_resolve_through_host_io_returns_the_ids_in_order_and_the_count_of_every_match() {
    let (server, store) = (server(), store());
    let (page, log) = resolve(&server, &store, &reference(None), "u1");
    assert_eq!(ids(&page), vec!["t2", "t5"]);
    assert_eq!(page.total, 4);
    assert_eq!(queries(&log), 2, "the by-id read and the re-count: {log:?}");
    assert!(log.iter().all(|r| !matches!(r, IoRequest::ListRows { .. })), "{log:?}");
    assert_eq!(server.in_flight(), 0);
}

#[test]
fn a_row_gone_or_now_hidden_is_omitted_and_the_total_is_recounted_through_the_host() {
    let (server, store) = (server(), store());
    store.delete("Ticket", "t2").unwrap();
    store
        .write("Ticket", "t5", &v(&json!({ "id": "t5", "status": "open", "score": 8, "owner": "u2" })))
        .unwrap();
    let (page, log) = resolve(&server, &store, &reference(None), "u1");
    assert!(page.rows.is_empty(), "{:?}", ids(&page));
    assert_eq!(page.total, 2, "t1 and t3 are what is left");
    assert_eq!(queries(&log), 2);
}

#[test]
fn the_current_viewers_read_policy_applies_to_the_host_rows() {
    let (server, store) = (server(), store());
    let (page, _) = resolve(&server, &store, &reference(None), "u2");
    assert!(page.rows.is_empty());
    assert_eq!(page.total, 0, "u2 sees none of the u1 reference's matches... only its own, which fail the reference's policy");
}

#[test]
fn total_none_resolves_with_one_read_and_no_recount() {
    let (server, store) = (server(), store());
    store.delete("Ticket", "t2").unwrap();
    let (page, log) = resolve(&server, &store, &reference(Some("none")), "u1");
    assert_eq!(ids(&page), vec!["t5"]);
    assert_eq!(page.total, 1, "the resolved window, not a count of every match");
    assert_eq!(queries(&log), 1, "{log:?}");
    assert!(log.iter().all(|r| match r {
        IoRequest::QueryRows { query, .. } => query.total == Some(orbital_core_base::row_set::RowTotalMode::None),
        _ => true,
    }));
}

#[test]
fn a_host_without_a_query_push_down_is_listed_and_the_result_is_the_same() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let store = store();
    let (page, log) = resolve(&server, &store, &reference(None), "u1");
    assert_eq!(ids(&page), vec!["t2", "t5"]);
    assert_eq!(page.total, 4);
    assert_eq!(queries(&log), 0);
    assert!(log.iter().any(|r| matches!(r, IoRequest::ListRows { .. })), "{log:?}");
}

#[test]
fn an_abandoned_resolve_flight_is_forgotten_and_cannot_be_resumed() {
    let (server, store) = (server(), store());
    let ServerResolve::Await { flight, .. } = server.resolve_rows(&reference(None), None).unwrap() else {
        panic!("a host-answered store awaits");
    };
    assert_eq!(server.in_flight(), 1);
    assert!(server.abandon(flight));
    assert_eq!(server.in_flight(), 0);
    assert!(server.resume_resolve(flight, Vec::new()).is_err());
    let _ = store;
}

#[test]
fn the_json_api_round_trips_a_flight() {
    use orbital_core_runtime::embed::wire::{IoAnswerWire, IoReplyWire};
    // a typed flight on a twin server supplies the typed request each JSON request stands for
    let (server, twin, store) = (server(), server(), store());
    let reference = reference(None);
    let host = BlockingHost { source: &store as &dyn EntitySource, service: None, substrate: None };
    for server in [&server, &twin] {
        identity::enable(server.kernel(), &[]);
        identity::sign_in_server(server, "u1", "u1", json!({}));
    }
    let mut typed = twin.resolve_rows(&reference, Some("u1")).unwrap();
    let mut out: Json = from_json_str(
        &server
            .resolve_rows_json(&serde_json::to_string(&reference).unwrap(), Some("u1"))
            .unwrap(),
    )
    .unwrap();
    while out["status"] == "await" {
        let ServerResolve::Await { flight: typed_flight, requests } = typed else { panic!("the flights diverged") };
        let replies: Vec<IoReplyWire> = requests
            .iter()
            .map(|p| IoReplyWire { id: p.id.raw(), answer: IoAnswerWire::from(&host.answer(&p.request)) })
            .collect();
        typed = twin
            .resume_resolve(
                typed_flight,
                replies.iter().cloned().map(IoReply::from).collect(),
            )
            .unwrap();
        out = from_json_str(
            &server
                .resume_resolve_json(out["flight"].as_u64().unwrap(), &serde_json::to_string(&replies).unwrap())
                .unwrap(),
        )
        .unwrap();
    }
    assert_eq!(out["status"], "done");
    assert_eq!(out["total"], json!(4));
    assert_eq!(out["rows"].as_array().unwrap().len(), 2);
}

/// Every row of `Ticket` as `viewer` reads it, answering every request from `store`; the requests it made come back too.
fn read_service(server: &EmbeddedServer, store: &InMemoryEntityCache, viewer: Option<&Json>) -> (RowPage, Vec<IoRequest>) {
    let mut log = Vec::new();
    let mut progress = server.read_entity_rows("Ticket", viewer).unwrap();
    loop {
        match progress {
            ServerResolve::Done(page) => return (page, log),
            ServerResolve::Await { flight, requests } => {
                assert!(log.len() < 8, "the flight does not settle: {log:?}");
                let replies = requests
                    .iter()
                    .map(|p| {
                        log.push(p.request.clone());
                        IoReply { id: p.id, answer: BlockingHost { source: store as &dyn EntitySource, service: None, substrate: None }.answer(&p.request) }
                    })
                    .collect();
                progress = server.resume_resolve(flight, replies).unwrap();
            }
        }
    }
}

// A service read lists the entity's store and narrows it by the entity's `@read` for the viewer the caller names.
#[test]
fn a_service_read_returns_the_rows_the_viewer_may_read_and_none_for_a_viewer_the_policy_denies() {
    let (server, store) = (server(), store());
    let (page, log) = read_service(&server, &store, Some(&json!({ "id": "u1" })));
    let mut seen = ids(&page);
    seen.sort();
    assert_eq!(seen, vec!["t1", "t2", "t3", "t4", "t5"]);
    assert_eq!(page.total, 5);
    assert!(log.iter().any(|r| matches!(r, IoRequest::ListRows { entity_type, .. } if entity_type == "Ticket")), "{log:?}");
    let (other, _) = read_service(&server, &store, Some(&json!({ "id": "u2" })));
    assert_eq!(ids(&other), vec!["t6"]);
    let (denied, _) = read_service(&server, &store, Some(&json!({ "id": "nobody" })));
    assert!(denied.rows.is_empty(), "control: a viewer owning no row reads none: {:?}", ids(&denied));
    assert_eq!(server.in_flight(), 0);
}

fn held_server() -> (EmbeddedServer, InMemoryEntityCache) {
    let mut program = schema_json();
    let orbital = &mut program["orbitals"][0];
    orbital["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "channel", "type": "string" }));
    orbital["entity"]["read_policy"] = json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]]);
    orbital["auxiliaryEntities"] = json!([{
        "name": "ChannelMember", "persistence": "persistent",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }],
        "access_waivers": { "read": "test fixture", "create": "test fixture", "update": "test fixture", "delete": "test fixture" }
    }]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    identity::enable(server.kernel(), &[]);
    let store = InMemoryEntityCache::new();
    for (id, channel) in [("t1", "c1"), ("t2", "c2")] {
        store.write("Ticket", id, &v(&json!({ "id": id, "channel": channel }))).unwrap();
    }
    store.write("ChannelMember", "m1", &v(&json!({ "id": "m1", "channel": "c1", "member": "ann" }))).unwrap();
    (server, store)
}

fn asks_of(request: &IoRequest, entity: &str) -> bool {
    matches!(request, IoRequest::ListRows { entity_type, .. } | IoRequest::QueryRows { entity_type, .. } if entity_type == entity)
}

#[test]
fn an_entity_read_under_held_parks_on_its_memberships() {
    let (server, store) = held_server();
    let (page, log) = read_service(&server, &store, Some(&json!({ "id": "ann" })));
    assert_eq!(ids(&page), vec!["t1"]);
    assert!(log.iter().any(|r| asks_of(r, "ChannelMember")), "{log:?}");
    assert_eq!(server.in_flight(), 0);
}

#[test]
fn control_an_entity_read_under_held_gives_a_non_member_nothing() {
    let (server, store) = held_server();
    let (page, _) = read_service(&server, &store, Some(&json!({ "id": "bob" })));
    assert!(page.rows.is_empty(), "{:?}", ids(&page));
}

#[test]
fn an_entity_read_under_held_fails_when_the_memberships_cannot_be_read() {
    let (server, store) = held_server();
    let mut progress = server.read_entity_rows("Ticket", Some(&json!({ "id": "ann" }))).unwrap();
    for _ in 0..8 {
        let ServerResolve::Await { flight, requests } = progress else { panic!("a failed membership read is never a page") };
        let mut asked_memberships = false;
        let replies = requests
            .iter()
            .map(|p| {
                let answer = match &p.request {
                    r @ IoRequest::ListRows { .. } if asks_of(r, "ChannelMember") => {
                        asked_memberships = true;
                        IoAnswer::Rows(Err("down".to_string()))
                    }
                    r @ IoRequest::QueryRows { .. } if asks_of(r, "ChannelMember") => {
                        asked_memberships = true;
                        IoAnswer::Page(Err("down".to_string()))
                    }
                    request => BlockingHost { source: &store as &dyn EntitySource, service: None, substrate: None }.answer(request),
                };
                IoReply { id: p.id, answer }
            })
            .collect();
        match server.resume_resolve(flight, replies) {
            Ok(next) => progress = next,
            Err(_) => {
                assert!(asked_memberships, "the flight ends on the membership failure");
                return;
            }
        }
    }
    panic!("the flight does not settle");
}

// G-ORBITAL-CORE-514: a later write of a step is judged without the membership the step removed.
/// The store is read in place: an answer is judged on the way out, where a host-answered store is never asked.
fn leaving_server() -> (EmbeddedServer, std::sync::Arc<InMemoryEntityCache>) {
    let rule = json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]]);
    let leave = json!(["persist", "delete", "ChannelMember", "m1"]);
    let close = json!(["persist", "update", "Ticket", { "id": "t1", "status": "closed" }]);
    let arm = |event: &str, effects: Json| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let mut program = schema_json();
    let orbital = &mut program["orbitals"][0];
    orbital["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "channel", "type": "string" }));
    orbital["entity"]["read_policy"] = rule.clone();
    orbital["entity"]["update_policy"] = rule;
    orbital["auxiliaryEntities"] = json!([{
        "name": "ChannelMember", "persistence": "persistent",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }],
        "create_policy": true, "delete_policy": true,
        "access_waivers": { "read": "test fixture", "update": "test fixture" }
    }]);
    orbital["traits"][0]["stateMachine"]["transitions"] = json!([
        arm("LEAVE_AND_CLOSE", json!([leave.clone(), close.clone()])),
        arm("LEAVE", json!([leave])),
        arm("CLOSE", json!([close])),
        arm("BATCH_LEAVE_AND_CLOSE", json!([["persist", "batch", [
            ["delete", "ChannelMember", "m1"], ["update", "Ticket", "t1", { "status": "closed" }]]]])),
        arm("BATCH_OTHER_LEAVES_AND_CLOSE", json!([["persist", "batch", [
            ["delete", "ChannelMember", "m2"], ["update", "Ticket", "t1", { "status": "closed" }]]]])),
        arm("BATCH_JOIN_AND_CLOSE", json!([["persist", "batch", [
            ["create", "ChannelMember", { "id": "m3", "channel": "c2", "member": "ann" }], ["update", "Ticket", "t2", { "status": "closed" }]]]])),
        arm("BATCH_MOVE_AND_CLOSE", json!([["persist", "batch", [
            ["update", "Ticket", "t1", { "channel": "c2" }], ["update", "Ticket", "t1", { "status": "closed" }]]]]))
    ]);
    let store = std::sync::Arc::new(InMemoryEntityCache::new());
    let server = EmbeddedServer::with_source(from_json_value(&program).unwrap(), store.clone() as std::sync::Arc<dyn EntitySource>, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    server.kernel().set_write_capabilities("Ticket", orbital_core_runtime::row_query::WriteCapabilities::full());
    server.kernel().set_write_capabilities("ChannelMember", orbital_core_runtime::row_query::WriteCapabilities::full());
    identity::enable(server.kernel(), &[]);
    store.write("Ticket", "t1", &v(&json!({ "id": "t1", "channel": "c1", "status": "open" }))).unwrap();
    store.write("Ticket", "t2", &v(&json!({ "id": "t2", "channel": "c2", "status": "open" }))).unwrap();
    store.write("ChannelMember", "m1", &v(&json!({ "id": "m1", "channel": "c1", "member": "ann" }))).unwrap();
    store.write("ChannelMember", "m2", &v(&json!({ "id": "m2", "channel": "c1", "member": "bob" }))).unwrap();
    crate::support::mount_session(&server, "Main", "ann");
    identity::sign_in_server(&server, "ann", "ann", json!({}));
    (server, store)
}

fn post_as_ann(server: &EmbeddedServer, store: &InMemoryEntityCache, event: &str) {
    let request = EventRequest { event: event.to_string(), target_trait: Some("Tickets".to_string()), client_id: Some("ann".to_string()), ..Default::default() };
    let mut progress = server.start("Main", request).unwrap();
    let (mut own, mut mine) = (None, true);
    loop {
        match progress {
            ServerProgress::Done(_) if mine => return,
            ServerProgress::Done(_) => {}
            ServerProgress::Await { flight, requests } => {
                let host = BlockingHost { source: store as &dyn EntitySource, service: None, substrate: None };
                let replies = requests.iter().map(|p| IoReply { id: p.id, answer: host.answer(&p.request) }).collect();
                progress = server.resume(flight, replies).unwrap();
                continue;
            }
            ServerProgress::Queued { ticket } => own = Some(ticket).filter(|_| mine).or(own),
        }
        let (ticket, next) = server.next().expect("the request still owes its answer");
        mine = own == Some(ticket);
        progress = next.unwrap();
    }
}

fn status_of_t1(store: &InMemoryEntityCache) -> Json {
    serde_json::to_value(store.read("Ticket", "t1").unwrap().as_ref()).unwrap()["status"].clone()
}

// expected red
#[test]
fn a_write_after_the_step_removed_its_own_membership_is_judged_without_it() {
    let (server, store) = leaving_server();
    post_as_ann(&server, &store, "LEAVE_AND_CLOSE");
    assert!(store.read("ChannelMember", "m1").map_or(true, |row| matches!(row.as_ref(), Value::Null)), "control: the membership was removed");
    assert_eq!(status_of_t1(&store), json!("open"), "a non-member updated the ticket");
}

fn row_is_gone(store: &InMemoryEntityCache, id: &str) -> bool {
    store.read("ChannelMember", id).map_or(true, |row| matches!(row.as_ref(), Value::Null))
}

#[test]
fn an_atomic_batch_judges_a_later_operation_without_the_membership_it_removes() {
    let (server, store) = leaving_server();
    post_as_ann(&server, &store, "BATCH_LEAVE_AND_CLOSE");
    assert_eq!(status_of_t1(&store), json!("open"), "a non-member updated the ticket");
    assert!(!row_is_gone(&store, "m1"), "a refused batch writes nothing");
}

#[test]
fn control_an_atomic_batch_removing_another_members_row_lands_whole() {
    let (server, store) = leaving_server();
    post_as_ann(&server, &store, "BATCH_OTHER_LEAVES_AND_CLOSE");
    assert_eq!(status_of_t1(&store), json!("closed"));
    assert!(row_is_gone(&store, "m2"));
}

#[test]
fn an_atomic_batch_judges_a_later_operation_with_the_membership_it_creates() {
    let (server, store) = leaving_server();
    post_as_ann(&server, &store, "BATCH_JOIN_AND_CLOSE");
    let row = serde_json::to_value(store.read("Ticket", "t2").unwrap().as_ref()).unwrap();
    assert_eq!(row["status"], json!("closed"), "a member by the batch's own write");
    assert!(!row_is_gone(&store, "m3"));
}

#[test]
fn control_an_atomic_batch_judges_a_second_write_to_a_row_as_the_first_left_it() {
    let (server, store) = leaving_server();
    post_as_ann(&server, &store, "BATCH_MOVE_AND_CLOSE");
    let row = serde_json::to_value(store.read("Ticket", "t1").unwrap().as_ref()).unwrap();
    assert_eq!(row["status"], json!("open"), "the row had left the viewer's channel");
    assert_eq!(row["channel"], json!("c1"), "a refused batch writes nothing");
}

#[test]
fn control_the_same_two_writes_in_two_requests_refuse_the_second() {
    let (server, store) = leaving_server();
    post_as_ann(&server, &store, "LEAVE");
    post_as_ann(&server, &store, "CLOSE");
    assert_eq!(status_of_t1(&store), json!("open"));
}

// G-ORBITAL-CORE-509: a create whose data has a field named `where`.
fn doc_server(effect: Json) -> (EmbeddedServer, InMemoryEntityCache) {
    let program = json!({ "name": "p", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Doc", "persistence": "persistent", "read_policy": true, "update_policy": true, "delete_policy": true,
            "access_waivers": { "create_anyone": true },
            "fields": [{ "name": "id", "type": "string" }, { "name": "where", "type": "string" }, { "name": "place", "type": "string" }] },
        "traits": [{ "name": "Docs", "linkedEntity": "Doc", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [effect] }] } }]
    }] });
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    (server, InMemoryEntityCache::new())
}

fn go_doc(server: &EmbeddedServer, store: &InMemoryEntityCache) {
    let request = EventRequest { event: "GO".to_string(), target_trait: Some("Docs".to_string()), client_id: Some("tab".to_string()), ..Default::default() };
    let mut progress = server.start("Main", request).unwrap();
    while let ServerProgress::Await { flight, requests } = progress {
        let host = BlockingHost { source: store as &dyn EntitySource, service: None, substrate: None };
        let replies = requests.iter().map(|p| IoReply { id: p.id, answer: host.answer(&p.request) }).collect();
        progress = server.resume(flight, replies).unwrap();
    }
}

// A trailing object with `where` is the persist's options, so bare data carrying that key leaves no data operand.
#[test]
fn a_create_whose_last_operand_is_data_with_a_where_key_is_refused_at_load() {
    let effect = json!(["persist", "create", "Doc", { "id": "d1", "where": "attic" }]);
    let program = json!({ "name": "p", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Doc", "persistence": "persistent", "read_policy": true, "update_policy": true, "delete_policy": true,
            "access_waivers": { "create_anyone": true },
            "fields": [{ "name": "id", "type": "string" }, { "name": "where", "type": "string" }] },
        "traits": [{ "name": "Docs", "linkedEntity": "Doc", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [effect] }] } }]
    }] });
    let refusal = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).err().expect("refused at load");
    assert!(format!("{refusal:?}").contains("ORB_LOAD_EFFECT_UNPARSEABLE"), "{refusal:?}");
}

#[test]
fn a_create_whose_data_has_a_field_named_where_and_trailing_options_creates_the_row() {
    let (server, store) = doc_server(json!(["persist", "create", "Doc", { "id": "d1", "where": "attic" }, { "emit": { "failure": "FAILED" } }]));
    go_doc(&server, &store);
    assert_eq!(serde_json::to_value(store.read("Doc", "d1").unwrap().as_ref()).unwrap()["where"], json!("attic"));
}

#[test]
fn control_a_create_with_any_other_field_name_creates_the_row() {
    let (server, store) = doc_server(json!(["persist", "create", "Doc", { "id": "d1", "place": "attic" }]));
    go_doc(&server, &store);
    assert_eq!(serde_json::to_value(store.read("Doc", "d1").unwrap().as_ref()).unwrap()["place"], json!("attic"));
}
