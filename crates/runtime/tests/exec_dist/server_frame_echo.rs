// The server role ends a dispatch by sealing the frames it wrote against the session's view record (K5, EXEC-DIST-7):
// one frame per private trait or `[shared]` entity, a `put` the first time the client is told of it and a `set` per
// field that changed after.

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use {orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed}, orbital_core_base::schema::types::OrbitalSchema};
use serde_json::{json, Value as Json};

fn schema() -> OrbitalSchema {
    let trait_of = |name: &str, entity: &str, arms: Json| {
        json!({ "name": name, "linkedEntity": entity,
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": arms } })
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "shared": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "v", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] }],
            "traits": [
                trait_of("Writer", "Doc", json!([{ "from": "idle", "to": "idle", "event": "WRITE", "effects": [["set", "@entity.v", "written"]] }])),
                trait_of("Sibling", "Doc", json!([])),
                trait_of("Private", "Note", json!([{ "from": "idle", "to": "idle", "event": "COUNT", "effects": [["set", "@entity.n", 3]] }])),
                trait_of("Bystander", "Note", json!([]))
            ]
        }]
    }))
    .unwrap()
}

fn run(server: &EmbeddedServer, event: &str, target: &str) -> EventResponse {
    run_as(server, None, event, target)
}

/// [`run`] in the session `tab`, which the test has mounted: it holds a view record from one request to the next.
fn run_tab(server: &EmbeddedServer, event: &str, target: &str) -> EventResponse {
    run_as(server, Some("tab"), event, target)
}

fn in_tab(request: EventRequest) -> EventRequest {
    EventRequest { client_id: Some("tab".to_string()), ..request }
}

fn run_as(server: &EmbeddedServer, client: Option<&str>, event: &str, target: &str) -> EventResponse {
    let request = EventRequest {
        event: event.to_string(),
        target_trait: Some(target.to_string()),
        client_id: client.map(str::to_string),
        ..Default::default()
    };
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| orbital_core_runtime::resumable::IoReply {
                        id: p.id,
                        answer: orbital_core_runtime::resumable::IoAnswer::Row(Err(
                            "no row".into()
                        )),
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn rows(response: &EventResponse) -> Json {
    let mut frames = std::collections::BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()
}

#[test]
fn a_shared_frame_is_one_frame_for_every_trait_bound_to_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "WRITE", "Writer"));
    assert_eq!(rows["$shared::Doc"]["v"], json!("written"));
    assert!(rows.get("Writer").is_none() && rows.get("Sibling").is_none(), "{rows}");
}

#[test]
fn a_private_frame_stays_with_its_trait_and_its_entitys_other_traits_do_not_see_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "COUNT", "Private"));
    assert_eq!(rows["Private"]["n"], json!(3));
    assert!(rows.get("Bystander").is_none(), "{rows}");
}

#[test]
fn control_with_no_frame_written_there_are_no_rows_to_echo() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = run(&server, "NOTHING_HANDLES_THIS", "Writer");
    assert!(response.frames.as_ref().is_none_or(|delta| delta.ops.is_empty() && delta.from == delta.to), "{:?}", response.frames);
}

// A dispatch row is the trait's id plus only what its steps wrote in that dispatch; only a mount carries whole rows.

fn row_keys(rows: &Json, trait_name: &str) -> Vec<String> {
    rows[trait_name].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
}

fn only_id_and(rows: &Json, trait_name: &str, written: &[&str]) -> bool {
    row_keys(rows, trait_name).iter().all(|k| k == "id" || written.contains(&k.as_str()))
}

fn mount_of(trait_name: &str) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        mount: Some(vec![MountSeed { r#trait: trait_name.to_string(), event: LifecycleEvent::Init }]),
        ..Default::default()
    }
}

fn start(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| orbital_core_runtime::resumable::IoReply {
                        id: p.id,
                        answer: orbital_core_runtime::resumable::IoAnswer::Row(Err("no row".into())),
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn list_schema(bump_resets_the_list: bool) -> OrbitalSchema {
    let items: Vec<Json> = (0..150).map(|i| json!({ "k": format!("item-{i:04}"), "pad": "x".repeat(80) })).collect();
    let mut bump = vec![json!(["set", "@entity.count", ["+", "@entity.count", 1]])];
    if bump_resets_the_list {
        bump.push(json!(["set", "@entity.items", "@entity.items"]));
    }
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Ledger", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "count", "type": "number", "default": 0 },
                { "name": "items", "type": "array", "items": { "type": "object", "properties": { "k": { "type": "string" }, "pad": { "type": "string" } } }, "default": items }
            ] },
            "traits": [{ "name": "Holder", "linkedEntity": "Ledger",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.count", 0]] },
                        { "from": "idle", "to": "idle", "event": "BUMP", "effects": bump }
                    ] } }]
        }]
    }))
    .unwrap()
}

fn bump_rows_bytes(server: &EmbeddedServer, requests: usize) -> (usize, Vec<Json>) {
    let mut bytes = 0;
    let mut all = Vec::new();
    for _ in 0..requests {
        let rows = rows(&run_tab(server, "BUMP", "Holder"));
        bytes += serde_json::to_string(&rows).unwrap().len();
        all.push(rows);
    }
    (bytes, all)
}

#[test]
fn a_counter_only_request_carries_the_counter_and_never_the_held_list() {
    let server = EmbeddedServer::new(list_schema(false), crate::support::SCHEDULER).unwrap();
    start(&server, in_tab(mount_of("Holder")));
    let (bytes, all) = bump_rows_bytes(&server, 50);
    for rows in &all {
        assert!(rows["Holder"].get("count").is_some(), "{rows}");
        assert!(rows["Holder"].get("items").is_none(), "the unchanged list rode the response");
    }
    assert!(bytes < 50 * 300, "{bytes} bytes over 50 requests");
}

#[test]
fn a_request_that_rewrites_the_list_with_the_value_it_holds_carries_no_list() {
    let server = EmbeddedServer::new(list_schema(true), crate::support::SCHEDULER).unwrap();
    start(&server, in_tab(mount_of("Holder")));
    let (bytes, all) = bump_rows_bytes(&server, 50);
    assert!(all.iter().all(|rows| rows["Holder"].get("items").is_none()), "the record knows the client holds it");
    assert!(bytes < 50 * 300, "{bytes} bytes over 50 requests");
}

#[test]
fn a_mount_request_returns_the_whole_row_with_the_list() {
    let server = EmbeddedServer::new(list_schema(false), crate::support::SCHEDULER).unwrap();
    let rows = rows(&start(&server, mount_of("Holder")));
    assert_eq!(rows["Holder"]["items"].as_array().map(Vec::len), Some(150), "{rows}");
    assert!(rows["Holder"].get("count").is_some());
}

#[test]
fn control_the_request_after_a_mount_returns_only_what_it_wrote() {
    let server = EmbeddedServer::new(list_schema(false), crate::support::SCHEDULER).unwrap();
    start(&server, in_tab(mount_of("Holder")));
    let after = rows(&run_tab(&server, "BUMP", "Holder"));
    assert!(only_id_and(&after, "Holder", &["count"]), "{after}");
}

fn doc_schema(extra_traits: Vec<Json>) -> OrbitalSchema {
    let mut traits = vec![
        json!({ "name": "WriterA", "linkedEntity": "Doc3", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "WRITE_V", "effects": [["set", "@entity.v", "written"]] }] } }),
        json!({ "name": "ReaderB", "linkedEntity": "Doc3", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }),
    ];
    traits.extend(extra_traits);
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc3", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "v", "type": "string", "default": "v0" },
                { "name": "w", "type": "string", "default": "w0" },
                { "name": "x", "type": "string", "default": "x0" }
            ] },
            "traits": traits
        }]
    }))
    .unwrap()
}

#[test]
fn a_shared_frames_written_field_alone_reaches_every_bound_trait() {
    let server = EmbeddedServer::new(doc_schema(vec![]), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "WRITE_V", "WriterA"));
    assert_eq!(rows["$shared::Doc3"]["v"], json!("written"), "{rows}");
    assert!(only_id_and(&rows, "$shared::Doc3", &["v"]), "{rows}");
}

#[test]
fn control_a_shared_field_no_trait_wrote_is_absent_from_every_row() {
    let server = EmbeddedServer::new(doc_schema(vec![]), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "WRITE_V", "WriterA"));
    assert!(rows["$shared::Doc3"].get("w").is_none() && rows["$shared::Doc3"].get("x").is_none(), "{rows}");
}

fn cascade_schema(second_writes: Json) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc3", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "v", "type": "string", "default": "v0" },
                { "name": "w", "type": "string", "default": "w0" },
                { "name": "x", "type": "string", "default": "x0" }
            ] },
            "traits": [
                { "name": "First", "linkedEntity": "Doc3", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO",
                        "effects": [["set", "@entity.v", "one"], ["emit", "HOP", {}]] }] } },
                { "name": "Second", "linkedEntity": "Doc3",
                  "listens": [{ "event": "HOP", "triggers": "ON_HOP", "source": { "kind": "trait", "trait": "First" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "ON_HOP", "effects": second_writes }] } }
            ]
        }]
    }))
    .unwrap()
}

#[test]
fn cascade_steps_writing_the_same_field_leave_the_last_value() {
    let server = EmbeddedServer::new(cascade_schema(json!([["set", "@entity.v", "two"]])), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "GO", "First"));
    assert_eq!(rows["$shared::Doc3"]["v"], json!("two"), "{rows}");
}

#[test]
fn cascade_steps_writing_different_fields_leave_both() {
    let server = EmbeddedServer::new(cascade_schema(json!([["set", "@entity.w", "second"]])), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "GO", "First"));
    let frame = &rows["$shared::Doc3"];
    assert_eq!(frame["v"], json!("one"), "{rows}");
    assert_eq!(frame["w"], json!("second"), "{rows}");
    assert!(frame.get("x").is_none(), "{rows}");
}

fn quiet_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "n", "type": "number", "default": 7 }
            ] },
            "traits": [
                { "name": "Pinger", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [] }] } },
                { "name": "Idle", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }
            ]
        }]
    }))
    .unwrap()
}

#[test]
fn a_step_that_wrote_nothing_still_has_its_row_with_no_fields() {
    let server = EmbeddedServer::new(quiet_schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let rows = rows(&run_tab(&server, "PING", "Pinger"));
    assert!(rows.get("Pinger").is_some(), "the stepped trait has no row: {rows}");
    assert!(only_id_and(&rows, "Pinger", &[]), "{rows}");
}

#[test]
fn control_a_trait_that_did_not_step_and_whose_frame_was_not_written_has_no_row() {
    let server = EmbeddedServer::new(quiet_schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let rows = rows(&run_tab(&server, "PING", "Pinger"));
    assert!(rows.get("Idle").is_none(), "{rows}");
}

#[test]
fn a_request_that_changes_nothing_carries_no_earlier_fields() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    run_tab(&server, "WRITE", "Writer");
    let later = rows(&run_tab(&server, "NOTHING_HANDLES_THIS", "Sibling"));
    assert!(later.as_object().is_some_and(|frames| frames.is_empty()), "{later}");
}

fn failing_schema(with_failure: bool) -> OrbitalSchema {
    let mut effects = vec![json!(["set", "@entity.v", "applied"])];
    if with_failure {
        effects.push(json!(["set", "@entity.w", ["behavior/ref", "Indigo Pioneer"]]));
    } else {
        effects.push(json!(["set", "@entity.w", "also"]));
    }
    effects.push(json!(["set", "@entity.x", "after"]));
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc4", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "v", "type": "string", "default": "v0" },
                { "name": "w", "type": "string", "default": "w0" },
                { "name": "x", "type": "string", "default": "x0" }
            ] },
            "traits": [{ "name": "Fails", "linkedEntity": "Doc4",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": effects }] } }]
        }]
    }))
    .unwrap()
}

#[test]
fn a_step_that_fails_reports_the_sets_it_applied_and_not_the_one_that_failed_or_the_ones_it_skipped() {
    let server = EmbeddedServer::new(failing_schema(true), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "GO", "Fails"));
    assert_eq!(rows["Fails"]["v"], json!("applied"), "{rows}");
    assert!(rows["Fails"].get("w").is_none() && rows["Fails"].get("x").is_none(), "{rows}");
}

#[test]
fn control_the_same_step_without_the_failure_reports_all_three_sets() {
    let server = EmbeddedServer::new(failing_schema(false), crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "GO", "Fails"));
    assert_eq!(rows["Fails"]["w"], json!("also"), "{rows}");
    assert_eq!(rows["Fails"]["x"], json!("after"), "{rows}");
}

// The client view (EXEC-DIST-8): the one projection a response takes on its way to a browser keeps an emit only when a
// client-run trait hears it, its emitter is client-run, it is `external`, or it carries a persist success.

fn handoff_schema() -> OrbitalSchema {
    let machine = |arms: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": arms });
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [
                { "name": "Source", "linkedEntity": "Job",
                  "emits": [{ "event": "OUTSIDE", "scope": "external" }, { "event": "ASK_PEER", "scope": "external" }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                      ["emit", "HANDOFF", { "blob": "server-only-payload" }],
                      ["emit", "ASK_PEER", { "blob": "a server peer consumes it" }],
                      ["emit", "PAINT", { "label": "for-the-client" }],
                      ["emit", "OUTSIDE", { "label": "for-hosts" }],
                      ["emit", "ASKED", { "q": "named-by-a-prop" }],
                      ["emit", "QUIET", { "q": "named-by-nothing" }],
                      ["render-ui", "main", { "type": "chat-bar", "sendEvent": "ASKED" }]] }])) },
                { "name": "Sink", "linkedEntity": "Job",
                  "listens": [{ "event": "HANDOFF", "triggers": "TAKE", "source": { "kind": "trait", "trait": "Source" } },
                              { "event": "ASK_PEER", "triggers": "TAKE", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "TAKE", "effects": [] }])) },
                { "name": "Painter", "linkedEntity": "Job", "dispatch": "client",
                  "listens": [{ "event": "PAINT", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "SHOW", "effects": [] }])) },
                { "name": "ClientSource", "linkedEntity": "Job", "dispatch": "client",
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "CLIENT_GO", "effects": [["emit", "FROM_CLIENT", { "n": 1 }]] }])) }
            ]
        }]
    }))
    .unwrap()
}

fn emitted_names(response: &EventResponse) -> Vec<String> {
    response.emitted_events.iter().map(|e| e.event.clone()).collect()
}

fn viewed(server: &EmbeddedServer, event: &str, target: &str) -> (EventResponse, EventResponse) {
    crate::support::mount_session(server, "Main", "tab");
    let full = run_tab(server, event, target);
    let view = server.kernel().client_view_for(full.clone(), None).unwrap();
    (full, view)
}

#[test]
fn the_client_view_drops_an_emit_only_server_traits_listen_to() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (full, view) = viewed(&server, "GO", "Source");
    assert!(emitted_names(&full).contains(&"HANDOFF".to_string()), "in-process consumers keep the full response");
    assert!(!emitted_names(&view).contains(&"HANDOFF".to_string()), "{:?}", emitted_names(&view));
}

#[test]
fn control_the_client_view_keeps_an_emit_a_client_run_trait_listens_to() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "GO", "Source");
    let paint = view.emitted_events.iter().find(|e| e.event == "PAINT").expect("PAINT kept");
    assert_eq!(serde_json::to_value(&paint.payload).unwrap(), json!({}), "the listener neither reads nor declares a field (G-CROSS-470)");
}

#[test]
fn control_a_client_listener_keeps_the_payload_fields_its_event_declares_though_no_step_reads_them() {
    let mut schema = serde_json::to_value(payload_schema(false)).unwrap();
    let painter = &mut schema["orbitals"][0]["traits"][1];
    painter["stateMachine"]["events"] = json!([{ "key": "SHOW", "payloadSchema": [{ "name": "reads", "type": "string", "required": true }] }]);
    painter["stateMachine"]["transitions"][0]["effects"] = json!([]);
    let server = EmbeddedServer::new(from_json_value(&schema).unwrap(), crate::support::SCHEDULER).unwrap();
    let mut full = run(&server, "GO", "Source");
    server.kernel().stamp_emitted_sources(&mut full);
    let view = server.kernel().client_view_for(full, None).unwrap();
    let paint = view.emitted_events.iter().find(|e| e.event == "PAINT").expect("PAINT kept");
    let payload = serde_json::to_value(paint.payload.clone()).unwrap();
    assert_eq!(payload["reads"], json!("a-large-blob"), "a declared field is validated on delivery: {payload}");
    assert!(payload.get("label").is_none(), "{payload}");
}

#[test]
fn control_the_client_view_keeps_an_external_emit() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "GO", "Source");
    assert!(emitted_names(&view).contains(&"OUTSIDE".to_string()), "{:?}", emitted_names(&view));
}

#[test]
fn the_client_view_drops_an_external_emit_a_server_trait_consumes() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (full, view) = viewed(&server, "GO", "Source");
    assert!(emitted_names(&full).contains(&"ASK_PEER".to_string()));
    assert!(!emitted_names(&view).contains(&"ASK_PEER".to_string()), "{:?}", emitted_names(&view));
}

#[test]
fn control_the_client_view_keeps_an_emit_whose_emitter_is_client_run() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "CLIENT_GO", "ClientSource");
    assert!(emitted_names(&view).contains(&"FROM_CLIENT".to_string()), "{:?}", emitted_names(&view));
}

// A deferred completion pushed to the tab carries its payload only when the completing trait runs on the client.
#[test]
fn a_server_trait_completion_carries_no_payload_to_the_browser() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let payload = from_json_value(&json!({ "text": "big" })).unwrap();
    assert_eq!(server.kernel().browser_completion_payload("Source", &payload), orbital_core_base::value::Value::Null);
}

#[test]
fn control_a_client_trait_completion_keeps_its_payload() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let payload: orbital_core_base::value::Value = from_json_value(&json!({ "text": "big" })).unwrap();
    assert_eq!(server.kernel().browser_completion_payload("ClientSource", &payload), payload);
}

#[test]
fn the_client_view_keeps_an_emit_only_a_pattern_prop_names() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (full, view) = viewed(&server, "GO", "Source");
    assert!(emitted_names(&full).contains(&"ASKED".to_string()));
    assert!(emitted_names(&view).contains(&"ASKED".to_string()), "a chat-bar sendEvent names it: {:?}", emitted_names(&view));
}

#[test]
fn control_the_client_view_drops_a_server_only_emit_no_pattern_prop_names() {
    let server = EmbeddedServer::new(handoff_schema(), crate::support::SCHEDULER).unwrap();
    let (full, view) = viewed(&server, "GO", "Source");
    assert!(emitted_names(&full).contains(&"QUIET".to_string()));
    assert!(!emitted_names(&view).contains(&"QUIET".to_string()), "{:?}", emitted_names(&view));
}

#[test]
fn a_server_fetch_mount_keeps_its_external_emit_for_a_client_listener() {
    use orbital_core_runtime::embed::EmbeddedKernel;
    use std::collections::HashSet;

    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main", "id": "orb_todo",
            "entity": { "name": "Todo", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "title", "type": "string" }
            ] },
            "auxiliaryEntities": [{ "name": "TodoScreen", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }
            ] }],
            "traits": [
                { "name": "TodoFetcher", "id": "trt_fetcher", "linkedEntity": "Todo",
                  "emits": [{ "event": "TODOS_LOADED", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                      "effects": [["fetch", "Todo", { "emit": { "success": "TODOS_LOADED" } }]] }] } },
                { "name": "TodoView", "id": "trt_view", "linkedEntity": "TodoScreen", "dispatch": "client",
                  "listens": [{ "event": "TODOS_LOADED", "triggers": "TODOS_LOADED",
                    "source": { "kind": "trait", "trait": "TodoFetcher", "traitId": "trt_fetcher" } }],
                  "stateMachine": { "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                    "transitions": [{ "from": "loading", "to": "ready", "event": "TODOS_LOADED",
                      "effects": [["render-ui", "main", { "type": "data-list", "entity": "@payload.data",
                        "fields": [{ "name": "title" }] }]] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "TodoFetcher" }, { "ref": "TodoView" }] }]
        }]
    })).unwrap();
    let server = EmbeddedServer::new(schema.clone(), crate::support::SCHEDULER).unwrap();
    let full = start(&server, EventRequest {
        event: "INIT".to_string(),
        mount: Some(vec![MountSeed { r#trait: "TodoFetcher".to_string(), event: LifecycleEvent::Init }]),
        ..Default::default()
    });
    assert!(full.effect_results.as_ref().is_some_and(|results| results.iter().any(|r|
        r.effect == orbital_core_runtime::effects::response::ServerEffectKind::Emit
            && r.target.as_deref() == Some("TODOS_LOADED"))));
    assert_eq!(emitted_names(&full), ["TODOS_LOADED"]);

    let mut projected = full.clone();
    server.kernel().stamp_emitted_sources(&mut projected);
    let projected = server.kernel().client_view_for(projected, None).unwrap();
    assert_eq!(emitted_names(&projected), ["TODOS_LOADED"], "{projected:?}");

    let client = EmbeddedKernel::new(schema, "todo-tab", crate::support::SCHEDULER).unwrap();
    let folded = client.apply_server_response(&projected, &HashSet::new()).unwrap();
    assert_eq!(folded.response.states.get("TodoView"), Some(&"ready".to_string()));
    assert!(folded.response.client_effects_by_trait.as_ref().is_some_and(|effects|
        effects.iter().any(|effect| effect.trait_name == "TodoView")));
}

fn mount_batch_schema(sibling_writes: bool) -> OrbitalSchema {
    let sibling_effects = if sibling_writes { json!([["set", "@entity.v", "fresh"]]) } else { json!([]) };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc3", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "v", "type": "string", "default": "" }
            ] },
            "traits": [
                { "name": "Early", "linkedEntity": "Doc3", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] } },
                { "name": "Late", "linkedEntity": "Doc3", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": sibling_effects }] } }
            ]
        }]
    }))
    .unwrap()
}

fn mount_both() -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        mount: Some(
            ["Early", "Late"]
                .map(|t| MountSeed { r#trait: t.to_string(), event: LifecycleEvent::Init })
                .to_vec(),
        ),
        ..Default::default()
    }
}

// EXEC-DIST-7 (G-ORB-051): a trait that stepped before a sibling wrote the shared row reports the fresh value.
#[test]
fn a_mount_batch_reports_the_final_shared_row_to_a_trait_that_stepped_before_its_sibling_wrote() {
    let server = EmbeddedServer::new(mount_batch_schema(true), crate::support::SCHEDULER).unwrap();
    let rows = rows(&start(&server, mount_both()));
    assert_eq!(rows["$shared::Doc3"]["v"], json!("fresh"), "{rows}");
    assert!(rows.get("Early").is_none() && rows.get("Late").is_none(), "{rows}");
}

#[test]
fn control_a_mount_batch_where_no_sibling_writes_keeps_the_default() {
    let server = EmbeddedServer::new(mount_batch_schema(false), crate::support::SCHEDULER).unwrap();
    let rows = rows(&start(&server, mount_both()));
    assert_eq!(rows["$shared::Doc3"]["v"], json!(""), "{rows}");
}

#[test]
fn an_intrinsic_field_of_a_shared_entity_reaches_the_client_in_its_traits_own_frame() {
    let trait_of = |name: &str| {
        json!({ "name": name, "linkedEntity": "Pg",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "NEXT", "effects": [["set", "@entity.page", 2], ["set", "@entity.tag", name]] }
            ] } })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Pg", "shared": true, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "page", "type": "number", "intrinsic": true },
                { "name": "tag", "type": "string" }
            ] },
            "traits": [trait_of("A"), trait_of("B")]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let rows = rows(&run(&server, "NEXT", "A"));
    assert_eq!(rows["A"]["page"], json!(2), "{rows}");
    assert!(rows["$shared::Pg"].get("page").is_none(), "{rows}");
    assert_eq!(rows["$shared::Pg"]["tag"], json!("A"), "{rows}");
    assert!(rows.get("B").is_none(), "{rows}");
}

// The client view sends a session's frames narrowed to the fields the browser reads (EXEC-DIST-8): a server-awaited
// trait's render reads, and, of a client-run trait, the reads of the steps the browser can run; a server-site effect's arguments and routes
// are the host's.

fn held_schema() -> OrbitalSchema {
    held_schema_with("server")
}

fn held_schema_with(holder_dispatch: &str) -> OrbitalSchema {
    let machine = |arms: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": arms });
    let fields = |names: &[&str]| {
        let mut all = vec![json!({ "name": "id", "type": "string" })];
        all.extend(names.iter().map(|n| json!({ "name": n, "type": "string" })));
        Json::Array(all)
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Box", "persistence": "runtime", "fields": fields(&["blob", "label", "guarded", "routed", "chained"]) },
            "auxiliaryEntities": [
                { "name": "Pad", "shared": true, "persistence": "runtime", "fields": fields(&["a", "b"]) },
                { "name": "Pane", "persistence": "runtime", "fields": fields(&["x", "y"]) }
            ],
            "traits": [
                { "name": "Holder", "linkedEntity": "Box", "dispatch": holder_dispatch,
                  "stateMachine": machine(json!([
                      { "from": "idle", "to": "idle", "event": "INIT", "guard": ["=", "@entity.guarded", null], "effects": [
                          ["call-service", "mailer", "send", { "body": "@entity.blob" }, { "emit": { "success": "TAKEN" } }],
                          ["emit", "NEXT", {}]] },
                      { "from": "idle", "to": "idle", "event": "TAKEN", "effects": [["set", "@entity.label", ["str/concat", "@entity.routed", "!"]]] },
                      { "from": "idle", "to": "idle", "event": "NEXT", "guard": ["!=", "@entity.chained", "stop"], "effects": [] },
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [
                          ["set", "@entity.blob", "a-large-held-value"],
                          ["set", "@entity.label", "shown"],
                          ["set", "@entity.guarded", "g"],
                          ["set", "@entity.routed", "r"],
                          ["set", "@entity.chained", "c"],
                          ["render-ui", "main", { "type": "typography", "content": "Now @entity.label" }]] }])) },
                { "name": "PadWriter", "linkedEntity": "Pad",
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.a", "1"], ["set", "@entity.b", "2"]] }])) },
                { "name": "PadMirror", "linkedEntity": "Pad", "dispatch": "client",
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "LOOK", "guard": ["=", "@entity.a", "1"], "effects": [] }])) },
                { "name": "Whole", "linkedEntity": "Pane",
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                      ["set", "@entity.x", "1"], ["set", "@entity.y", "2"],
                      ["render-ui", "main", { "type": "data-grid", "entity": "@entity" }]] }])) }
            ]
        }]
    }))
    .unwrap()
}

#[test]
fn the_client_view_keeps_a_server_traits_held_field_no_browser_step_reads_on_the_host() {
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    let (full, view) = viewed(&server, "GO", "Holder");
    assert_eq!(rows(&full)["Holder"]["blob"], json!("a-large-held-value"), "in-process consumers keep every written field");
    let shown = rows(&view);
    assert!(shown["Holder"].get("blob").is_none(), "read only by a server-site effect's arguments: {shown}");
    assert!(shown["Holder"].get("routed").is_none(), "read only by a step a server-site effect's route reaches: {shown}");
}

#[test]
fn control_the_client_view_of_a_server_trait_keeps_only_the_field_a_render_reads() {
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "GO", "Holder");
    let shown = rows(&view);
    assert_eq!(shown["Holder"]["label"], json!("shown"), "a render reads it, inside text: {shown}");
    assert!(shown["Holder"].get("guarded").is_none(), "a server trait's guard is the host's, the browser never steps it: {shown}");
    assert!(shown["Holder"].get("chained").is_none(), "a server trait's step reached by an emit is the host's: {shown}");
}

#[test]
fn control_the_client_view_of_a_client_trait_keeps_the_fields_a_browser_step_reads() {
    let server = EmbeddedServer::new(held_schema_with("client"), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "GO", "Holder");
    let shown = rows(&view);
    assert_eq!(shown["Holder"]["label"], json!("shown"), "a render reads it, inside text: {shown}");
    assert_eq!(shown["Holder"]["guarded"], json!("g"), "the INIT guard reads it: {shown}");
    assert_eq!(shown["Holder"]["chained"], json!("c"), "a step INIT's browser-site emit reaches reads it: {shown}");
}

fn browser_view_naming_no_client(stateful: bool) -> Json {
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    server.set_stateful(stateful);
    // A wire request on the program's own door: the gate is not what this view test measures (G-CROSS-959 deny by default).
    let browser = orbital_core_runtime::kernel::request::RequestCaller { wire: true, client: Some(false), ..Default::default() };
    let request = EventRequest { event: "GO".into(), target_trait: Some("Holder".into()), ..Default::default() };
    let full = match server.start_as("Main", request, browser).unwrap() {
        ServerProgress::Done(response) => response,
        _ => panic!("GO asks the host nothing"),
    };
    rows(&server.kernel().client_view_for(full, None).unwrap())
}

#[test]
fn the_client_view_of_a_browser_request_naming_no_client_drops_a_held_field_on_a_stateful_server() {
    let shown = browser_view_naming_no_client(true);
    assert!(shown["Holder"].get("blob").is_none(), "{shown}");
    assert_eq!(shown["Holder"]["label"], json!("shown"), "{shown}");
}

#[test]
fn control_a_stateless_server_sends_every_field_the_browser_carries_back() {
    let shown = browser_view_naming_no_client(false);
    assert_eq!(shown["Holder"]["blob"], json!("a-large-held-value"), "{shown}");
}

#[test]
fn the_client_view_keeps_only_what_a_client_trait_bound_to_a_shared_frame_reads() {
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "GO", "PadWriter");
    let shown = rows(&view);
    assert_eq!(shown["$shared::Pad"]["a"], json!("1"), "{shown}");
    assert!(shown["$shared::Pad"].get("b").is_none(), "{shown}");
}

#[test]
fn control_a_render_that_reads_the_whole_entity_keeps_every_field() {
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    let (_, view) = viewed(&server, "GO", "Whole");
    let shown = rows(&view);
    assert_eq!((shown["Whole"]["x"].clone(), shown["Whole"]["y"].clone()), (json!("1"), json!("2")), "{shown}");
}

#[test]
fn control_an_unversioned_delta_reaches_the_browser_whole() {
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    let mut full = run(&server, "GO", "Holder");
    if let Some(delta) = full.frames.as_mut() {
        delta.session = None;
    }
    let view = server.kernel().client_view_for(full, None).unwrap();
    assert_eq!(rows(&view)["Holder"]["blob"], json!("a-large-held-value"), "a stateless host's browser carries the state back");
}

// A frame field holding rows is judged by the rows' own entity, not by the entity of the trait whose frame it is.
fn shelf_frame() -> (Json, Json) {
    let fields = json!([{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }]);
    let listed = json!([{ "id": "1", "owner": "pub" }, { "id": "2", "owner": "bo" }]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Shelf", "persistence": "runtime", "read_policy": true, "fields": [
                { "name": "id", "type": "string" },
                { "name": "secrets", "type": "array", "items": { "type": "object", "record": "Secret", "properties": { "id": { "type": "string" }, "owner": { "type": "string" } } }, "default": listed }
            ] },
            "auxiliaryEntities": [{ "name": "Secret", "persistence": "runtime", "read_policy": ["=", "@entity.owner", "pub"], "fields": fields }],
            "traits": [{ "name": "Holder", "linkedEntity": "Shelf", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "data-grid", "entity": "@entity.secrets" }]] }
            ] } }]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let full = start(&server, mount_of("Holder"));
    let view = server.kernel().client_view_for(full.clone(), None).unwrap();
    (rows(&full), rows(&view))
}

#[test]
fn a_frame_holding_a_list_of_rows_loses_the_rows_the_client_may_not_read() {
    let (full, view) = shelf_frame();
    assert_eq!(full["Holder"]["secrets"].as_array().map(Vec::len), Some(2), "{full}");
    assert_eq!(view["Holder"]["secrets"], json!([{ "id": "1", "owner": "pub" }]), "{view}");
}

// EXEC-DIST-8 (G-CROSS-470): an emit kept for a client listener carries of its payload only the fields the browser's
// listeners read; an emit kept for any other reason (a client emitter, a pattern prop, an external contract) is whole.

fn payload_schema(whole: bool) -> OrbitalSchema {
    let machine = |arms: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": arms });
    let show = if whole {
        json!([["emit", "FORWARD", "@payload"]])
    } else {
        json!([["set", "@entity.n", "@payload.label"]])
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "string" }] },
            "traits": [
                { "name": "Source", "linkedEntity": "Job",
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                      ["emit", "PAINT", { "label": "for-the-client", "reads": "a-large-blob" }]] }])) },
                { "name": "Painter", "linkedEntity": "Job", "dispatch": "client",
                  "listens": [{ "event": "PAINT", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": machine(json!([{ "from": "idle", "to": "idle", "event": "SHOW", "effects": show }])) }
            ]
        }]
    }))
    .unwrap()
}

fn painted_payload(whole: bool) -> (Json, Json) {
    let server = EmbeddedServer::new(payload_schema(whole), crate::support::SCHEDULER).unwrap();
    let mut full = run(&server, "GO", "Source");
    server.kernel().stamp_emitted_sources(&mut full);
    let view = server.kernel().client_view_for(full.clone(), None).unwrap();
    let payload = |response: &EventResponse| {
        let paint = response.emitted_events.iter().find(|e| e.event == "PAINT").expect("PAINT stays for the client listener");
        serde_json::to_value(paint.payload.clone()).unwrap()
    };
    (payload(&full), payload(&view))
}

#[test]
fn the_client_view_sends_an_emit_payload_only_the_fields_a_client_listener_reads() {
    let (full, view) = painted_payload(false);
    assert_eq!(full["reads"], json!("a-large-blob"), "in-process consumers keep the whole payload");
    assert_eq!(view["label"], json!("for-the-client"), "{view}");
    assert!(view.get("reads").is_none(), "no browser step reads it: {view}");
}

#[test]
fn control_a_client_listener_that_reads_the_whole_payload_gets_every_field() {
    let (_, view) = painted_payload(true);
    assert_eq!(view["reads"], json!("a-large-blob"), "{view}");
    assert_eq!(view["label"], json!("for-the-client"), "{view}");
}

fn live_candidates(emitter: &str) -> Vec<String> {
    let trait_of = |name: &str| {
        json!({ "name": name, "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
            "emits": [{ "event": "SAID", "scope": "external" }] })
    };
    let mut painter = trait_of("Painter");
    painter["dispatch"] = json!("client");
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [trait_of("Worker"), trait_of("Viewer"), painter],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }, { "ref": "Painter" }] },
                { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }] }
            ]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let response: EventResponse = from_json_value(&json!({
        "emittedEvents": [{ "event": "SAID", "source": { "orbital": "Main", "trait": emitter } }]
    }))
    .unwrap();
    server.kernel().server_run_emits(&response).into_iter().map(|e| e.event).collect()
}

#[test]
fn a_boot_traits_emit_no_browser_trait_listens_to_is_still_a_live_candidate() {
    assert_eq!(live_candidates("Worker"), ["SAID"]);
}

#[test]
fn a_server_route_traits_emit_is_a_live_candidate() {
    assert_eq!(live_candidates("Viewer"), ["SAID"]);
}

#[test]
fn control_a_browser_run_traits_emit_is_no_live_candidate() {
    assert!(live_candidates("Painter").is_empty());
}
