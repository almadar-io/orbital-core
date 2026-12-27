// K5 (EXEC-DIST-7): a response's frames are a versioned delta against the session's view record. The server seals what
// a dispatch wrote, a client applies a delta only at the version it starts from, a repeat is a no-op, a gap asks for a
// snapshot, and an empty diff does not bump the version.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use crate::support::identity;
use orbital_core_runtime::effects::{FrameDelta, FrameOp};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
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
    .unwrap()
}

fn request(event: &str, client: &str, field: &str, value: &str) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Writer".to_string()),
        client_id: Some(client.to_string()),
        payload: Some(from_json_value(&json!({ field: value })).unwrap()),
        ..Default::default()
    }
}

fn done(progress: ServerProgress) -> EventResponse {
    match progress {
        ServerProgress::Done(response) => response,
        _ => panic!("the dispatch ran to its end"),
    }
}

fn send(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    done(server.start("Main", request).unwrap())
}

fn delta(response: &EventResponse) -> &FrameDelta {
    response
        .frames
        .as_ref()
        .expect("the dispatch wrote a frame")
}

fn held(frames: &BTreeMap<String, orbital_core_base::value::ValueMap>) -> serde_json::Value {
    serde_json::to_value(frames).unwrap()
}

#[test]
fn a_session_numbers_its_deltas_and_ops_are_absolute() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let first = send(&server, request("SET_V", "tab", "v", "one"));
    let first = delta(&first);
    assert_eq!(
        (first.session.as_deref(), first.from, first.to),
        (Some("tab"), 0, 1)
    );
    assert!(
        first.is_snapshot(),
        "a record's first delta starts from nothing: {first:?}"
    );
    let second = send(&server, request("SET_V", "tab", "v", "two"));
    let second = delta(&second);
    assert_eq!((second.from, second.to), (1, 2));
    assert_eq!(
        second.ops,
        vec![set("v", "two")]
    );
}

#[test]
fn an_empty_diff_is_no_delta_and_no_version_bump() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    send(&server, request("SET_V", "tab", "v", "one"));
    let repeat = send(&server, request("SET_V", "tab", "v", "one"));
    let repeat = delta(&repeat);
    assert!(repeat.ops.is_empty() && repeat.from == repeat.to, "{repeat:?}");
    let next = send(&server, request("SET_V", "tab", "v", "two"));
    assert_eq!(
        (delta(&next).from, delta(&next).to),
        (1, 2),
        "the identical write did not bump the version"
    );
}

#[test]
fn frames_since_the_current_version_is_empty_and_any_other_is_a_snapshot() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    send(&server, request("SET_V", "tab", "v", "one"));
    send(&server, request("SET_W", "tab", "w", "two"));
    let ask = |since| {
        let answer = send(
            &server,
            EventRequest {
                client_id: Some("tab".into()),
                frames_since: Some(since),
                ..Default::default()
            },
        );
        answer.frames.expect("the answer carries frames")
    };
    let current = ask(2);
    assert!(
        current.ops.is_empty() && (current.from, current.to) == (2, 2),
        "{current:?}"
    );
    for behind in [0, 1, 7] {
        let snapshot = ask(behind);
        assert!(
            snapshot.is_snapshot() && snapshot.to == 2,
            "since {behind}: {snapshot:?}"
        );
        let mut frames = BTreeMap::new();
        snapshot.fold_into(&mut frames);
        assert_eq!(held(&frames)["Writer"]["v"], json!("one"));
        assert_eq!(held(&frames)["Writer"]["w"], json!("two"));
    }
}

#[test]
fn a_fork_keeps_no_record_and_its_delta_has_no_cursor() {
    let fork = EmbeddedServer::new(schema(), crate::support::SCHEDULER)
        .unwrap()
        .fork_session()
        .unwrap();
    crate::support::mount_session(&fork, "Main", "tab");
    let anonymous = send(&fork, request("SET_V", "tab", "v", "x"));
    assert_eq!(
        delta(&anonymous).session,
        None,
        "a stateless host cannot number its answers"
    );
    assert_eq!(fork.kernel().view_records_held(), 0);
    assert_eq!(
        delta(&anonymous).ops,
        vec![set("v", "x")]
    );
    let asked = send(
        &fork,
        EventRequest {
            client_id: Some("tab".into()),
            frames_since: Some(0),
            ..Default::default()
        },
    );
    assert!(
        !asked.success && asked.frames.is_none(),
        "a snapshot is not available from a host that keeps none"
    );
}

#[test]
fn an_ended_sessions_record_is_freed_with_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let stream = server.open_session_stream("tab");
    send(&server, request("SET_V", "tab", "v", "one"));
    assert_eq!(server.kernel().view_records_held(), 1);
    server.close_session_stream(stream);
    assert_eq!(
        server.kernel().view_records_held(),
        0,
        "the record went with its session"
    );
}

fn client() -> EmbeddedKernel {
    EmbeddedKernel::new(schema(), "tab", crate::support::SCHEDULER).unwrap()
}

fn answer(frames: FrameDelta) -> EventResponse {
    EventResponse {
        success: true,
        frames: Some(frames),
        ..Default::default()
    }
}

fn frame_of(k: &EmbeddedKernel) -> serde_json::Value {
    serde_json::to_value(k.kernel().program_turn().snapshot_trait("Writer", None).entity).unwrap()
}

fn versioned(from: u64, to: u64, ops: Vec<FrameOp>) -> FrameDelta {
    FrameDelta {
        session: Some("tab".into()),
        epoch: None,
        from,
        to,
        ops,
        identity: None,
        theme: None,
        locale: None,
    }
}

fn set(field: &str, value: &str) -> FrameOp {
    FrameOp::Set {
        frames: vec![("Writer".into(), from_json_value(&json!({ field: value })).unwrap())],
    }
}

#[test]
fn a_client_applies_a_delta_only_at_the_version_it_starts_from() {
    let k = client();
    let applied = k
        .apply_server_response(
            &answer(versioned(0, 1, vec![set("v", "one")])),
            &HashSet::new(),
        )
        .unwrap();
    assert_eq!(frame_of(&k)["v"], json!("one"));
    assert!(applied.resync.is_none());
    let next = k
        .apply_server_response(
            &answer(versioned(1, 2, vec![set("w", "two")])),
            &HashSet::new(),
        )
        .unwrap();
    assert!(next.resync.is_none());
    assert_eq!(frame_of(&k)["w"], json!("two"));
}

#[test]
fn a_repeat_changes_nothing_and_a_stale_repaint_does_not_overwrite_a_newer_value() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set("v", "one")])),
        &HashSet::new(),
    )
    .unwrap();
    k.apply_server_response(
        &answer(versioned(1, 2, vec![set("v", "two")])),
        &HashSet::new(),
    )
    .unwrap();
    let stale = k
        .apply_server_response(
            &answer(versioned(0, 1, vec![set("v", "one")])),
            &HashSet::new(),
        )
        .unwrap();
    assert!(stale.resync.is_none(), "a late delta is dropped, not a gap");
    assert_eq!(
        frame_of(&k)["v"],
        json!("two"),
        "the stale repaint did not win"
    );
    k.apply_server_response(
        &answer(versioned(1, 2, vec![set("v", "two")])),
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(frame_of(&k)["v"], json!("two"));
}

#[test]
fn a_gap_applies_nothing_and_asks_for_the_snapshot_from_the_version_held() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set("v", "one")])),
        &HashSet::new(),
    )
    .unwrap();
    let gap = k
        .apply_server_response(
            &answer(versioned(3, 4, vec![set("v", "four")])),
            &HashSet::new(),
        )
        .unwrap();
    let resync = gap.resync.expect("version 2 and 3 were lost");
    assert_eq!((resync.session.as_str(), resync.since), ("tab", 1));
    assert_eq!(
        frame_of(&k)["v"],
        json!("one"),
        "the delta that skipped ahead was not applied"
    );
    let snapshot = versioned(
        0,
        4,
        vec![
            FrameOp::Clear,
            FrameOp::Put {
                frame: "Writer".into(),
                fields: from_json_value(&json!({ "v": "four", "w": "x" })).unwrap(),
            },
        ],
    );
    let healed = k
        .apply_server_response(&answer(snapshot), &HashSet::new())
        .unwrap();
    assert!(healed.resync.is_none());
    assert_eq!(
        (frame_of(&k)["v"].clone(), frame_of(&k)["w"].clone()),
        (json!("four"), json!("x"))
    );
    let after = k
        .apply_server_response(
            &answer(versioned(4, 5, vec![set("v", "five")])),
            &HashSet::new(),
        )
        .unwrap();
    assert!(after.resync.is_none() && frame_of(&k)["v"] == json!("five"));
}

#[test]
fn a_gap_is_handed_out_once_and_a_newly_held_delta_asks_again() {
    let k = client();
    k.apply_server_response(&answer(versioned(0, 1, vec![set("v", "one")])), &HashSet::new()).unwrap();
    let gap = k.apply_server_response(&answer(versioned(3, 4, vec![set("v", "four")])), &HashSet::new()).unwrap();
    assert_eq!(gap.resync.map(|r| r.since), Some(1), "the fold that held the delta asks");
    assert!(k.frames_resync().is_none(), "the same gap is not asked for a second time");
    let more = k.apply_server_response(&answer(versioned(4, 5, vec![set("v", "five")])), &HashSet::new()).unwrap();
    assert_eq!(more.resync.map(|r| r.since), Some(1), "control: a delta held after it asks again, so a lost resync is retried");
    assert!(k.frames_resync().is_none());
}

#[test]
fn a_snapshot_forgets_a_frame_the_server_no_longer_holds() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set("v", "one")])),
        &HashSet::new(),
    )
    .unwrap();
    k.apply_server_response(
        &answer(versioned(0, 2, vec![FrameOp::Clear])),
        &HashSet::new(),
    )
    .unwrap();
    assert!(
        frame_of(&k).is_null() || frame_of(&k).get("v").is_none(),
        "{}",
        frame_of(&k)
    );
}

#[test]
fn what_a_client_paints_is_its_own_sealed_delta_of_what_the_server_wrote() {
    let k = client();
    let applied = k
        .apply_server_response_since(
            &answer(versioned(0, 1, vec![set("v", "one")])),
            &HashSet::new(), None,
        )
        .unwrap();
    let painted = applied
        .response
        .frames
        .expect("the fold reports the frames it painted");
    assert_eq!(painted.session.as_deref(), Some("$program"));
    assert!(
        matches!(painted.ops.last(), Some(FrameOp::Put { frame, fields }) if frame == "Writer" && fields.get("v") == Some(&"one".into())),
        "{painted:?}"
    );
}

#[test]
fn one_set_op_carries_every_frame_and_field_a_dispatch_changed() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    send(&server, request("SET_V", "tab", "v", "one"));
    let first = send(&server, request("SET_V", "tab", "v", "two"));
    assert_eq!(delta(&first).ops.len(), 1, "{:?}", delta(&first).ops);
    let wire = serde_json::to_value(delta(&first)).unwrap();
    assert_eq!(wire["ops"], json!([["set", { "Writer": { "v": "two" } }]]));
    let back: FrameDelta = from_json_value(&wire).unwrap();
    assert_eq!(&back, delta(&first));
}

/// A tick the server runs for itself writes the program session's frame; a client's frames are its own session's
/// (EXEC-DIST-9, `kernel/frames.rs` `frame_slot`/`session_eid`), so no client view can miss it as a frame delta.
#[test]
fn a_server_tick_writes_the_program_sessions_frame_and_no_clients_view() {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{ "name": "Ticker", "linkedEntity": "Doc",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "TOUCH", "effects": [["set", "@entity.n", 1]] }] },
                "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }] }]
        }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    send(
        &server,
        EventRequest { event: "TOUCH".into(), target_trait: Some("Ticker".into()), client_id: Some("tab".into()), ..Default::default() },
    );
    let beat = orbital_core_runtime::kernel::viewer_dispatch::isolated_step_start("Ticker".to_string(), None, String::new(), orbital_core_base::value::Value::Null, Some("beat".to_string()), None);
      crate::support::door::run_start(&server.kernel().program_turn(), None, beat).unwrap();
    let tab = send(&server, EventRequest { client_id: Some("tab".into()), frames_since: Some(0), ..Default::default() });
    let mut frames = BTreeMap::new();
    tab.frames.expect("snapshot").fold_into(&mut frames);
    assert_eq!(held(&frames)["Ticker"]["n"], json!(1), "the tab keeps its own frame; the tick did not reach it");
    let program = server.kernel().program_turn().frames_since(0);
    assert!(program.is_some(), "the program session has its own record");
}

fn viewer_of(k: &EmbeddedKernel) -> serde_json::Value {
    serde_json::to_value(k.kernel().program_turn().session_viewer().unwrap()).unwrap()
}

fn identity_client() -> EmbeddedKernel {
    let k = client();
    identity::enable(k.kernel(), &["role"]);
    k
}

fn identity_server() -> EmbeddedServer {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    identity::enable(server.kernel(), &["role"]);
    server
}

// A substrate rule reads `@user.roster` to stay open in a program that signs no one in.
#[test]
fn the_viewer_says_whether_the_program_keeps_an_identity_roster() {
    assert_eq!(viewer_of(&client())["roster"], json!(false), "no identity entity: no roster");
    assert_eq!(viewer_of(&identity_client())["roster"], json!(true), "an identity entity: a roster");
}

// EXEC-IDENTITY-4: the server's bound identity reaches the client in its frame delta, so `@user` is one value on both sides.
#[test]
fn a_client_reads_the_servers_bound_identity_from_the_frame_that_carries_it() {
    let server = identity_server();
    let k = identity_client();
    assert!(k.kernel().program_turn().identity_pending(), "before any frame the client has not been told its identity");
    assert_eq!(viewer_of(&k)["id"], json!("anonymous"));
    let signed_in = identity::sign_in_server(&server, "tab", "u1", json!({ "role": "admin" }));
    k.apply_server_response(&signed_in, &HashSet::new()).unwrap();
    assert!(!k.kernel().program_turn().identity_pending());
    let user = viewer_of(&k);
    assert_eq!((user["id"].clone(), user["role"].clone()), (json!("u1"), json!("admin")));
}

#[test]
fn a_sign_out_frame_returns_the_client_to_the_anonymous_viewer() {
    let server = identity_server();
    let k = identity_client();
    k.apply_server_response(&identity::sign_in_server(&server, "tab", "u1", json!({ "role": "admin" })), &HashSet::new()).unwrap();
    let out = identity::sign_out_server(&server, "tab");
    assert_eq!(out.frames.as_ref().and_then(|d| d.identity.clone()), Some(Default::default()), "{:?}", out.frames);
    k.apply_server_response(&out, &HashSet::new()).unwrap();
    assert_eq!(viewer_of(&k)["id"], json!("anonymous"));
    assert!(!k.kernel().program_turn().identity_pending(), "anonymous is a told identity, not a pending one");
}

#[test]
fn an_unchanged_identity_is_not_resent_and_a_snapshot_carries_it() {
    let server = identity_server();
    let signed_in = identity::sign_in_server(&server, "tab", "u1", json!({ "role": "admin" }));
    assert!(signed_in.frames.as_ref().is_some_and(|d| d.identity.is_some()));
    let write = send(&server, request("SET_V", "tab", "v", "one"));
    assert!(delta(&write).identity.is_none(), "{:?}", write.frames);
    let turn = server.kernel().host_turn(Some("tab"));
    let snap = turn.frames_since(0).expect("a record");
    drop(turn);
    assert!(snap.is_snapshot() && snap.identity.clone().is_some_and(|i| i.user.is_some()), "{snap:?}");
}

#[test]
fn another_sessions_identity_never_reaches_this_client() {
    let server = identity_server();
    identity::sign_in_server(&server, "tab-a", "u1", json!({ "role": "admin" }));
    crate::support::mount_session(&server, "Main", "tab-b");
    let other = send(&server, request("SET_V", "tab-b", "v", "x"));
    let mirrored = delta(&other).identity.clone().expect("the first delta tells the identity");
    assert!(mirrored.user.is_none(), "tab-b never signed in: {mirrored:?}");
}

// EXEC-ENDPOINT-5 on the view record: an orbital whose every page is a protocol endpoint is the server's and is not in
// the client's program, so its traits' frames never enter a client session's record, never advance its version, and
// never reach a snapshot the client folds (G-CROSS-396).
fn hosted_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "Main",
              "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "v", "type": "string" }] },
              "traits": [{ "name": "Writer", "linkedEntity": "Doc",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SET_V", "effects": [["set", "@entity.v", "@payload.v"]] }] } }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Writer" }] }] },
            { "name": "Host",
              "entity": { "name": "Binding", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "bound", "type": "string" }] },
              "traits": [{ "name": "Binder", "linkedEntity": "Binding",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "BIND", "effects": [["set", "@entity.bound", "@payload.v"]] }] } }],
              "pages": [{ "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "Binder" }] }] }
        ]
    }))
    .unwrap()
}

fn hosted_send(server: &EmbeddedServer, orbital: &str, target: &str, event: &str, value: &str) -> EventResponse {
    let request = EventRequest {
        event: event.to_string(),
        target_trait: Some(target.to_string()),
        client_id: Some("tab".to_string()),
        payload: Some(from_json_value(&json!({ "v": value })).unwrap()),
        ..Default::default()
    };
    done(server.start(orbital, request).unwrap())
}

#[test]
fn a_host_endpoint_orbitals_write_never_enters_the_clients_view_record() {
    let server = EmbeddedServer::new(hosted_schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let first = hosted_send(&server, "Main", "Writer", "SET_V", "one");
    let first_to = delta(&first).to;
    hosted_send(&server, "Host", "Binder", "BIND", "u1");
    let next = hosted_send(&server, "Main", "Writer", "SET_V", "two");
    assert_eq!(delta(&next).from, first_to, "the host's write left no gap in the client's versions: {:?}", next.frames);
    let turn = server.kernel().host_turn(Some("tab"));
    let snapshot = turn.frames_since(0).expect("a record");
    drop(turn);
    let mut frames = BTreeMap::new();
    snapshot.fold_into(&mut frames);
    assert!(!frames.contains_key("Binder"), "the host's frame is not the client's: {frames:?}");
    assert_eq!(held(&frames)["Writer"]["v"], json!("two"), "control: the client's own frame is in the snapshot");
}

// The same rule for a keyed row: its frame and its state are filed under the trait and the row, and the trait decides.
// Review launchpad detail: std-cli states `stepOwner: "viewer"`, so a deploy's keyed command row stepped in the viewer's
// session and its state went to a browser whose program has no such trait (G-ORBITAL-CORE-473).
fn keyed_host_schema(host_pages: serde_json::Value, home_lists: &[&str]) -> OrbitalSchema {
    let home: Vec<_> = std::iter::once("Writer").chain(home_lists.iter().copied()).map(|name| json!({ "ref": name })).collect();
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "Main",
              "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "v", "type": "string" }] },
              "traits": [{ "name": "Writer", "linkedEntity": "Doc",
                  "emits": [{ "event": "ASKED", "scope": "external", "payloadSchema": [{ "name": "stage", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SET_V",
                          "effects": [["set", "@entity.v", "@payload.v"], ["emit", "ASKED", { "stage": "@payload.v" }]] }] } }],
              "pages": [{ "name": "Home", "path": "/", "traits": home }] },
            { "name": "Host",
              "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string" }] },
              "traits": [{ "name": "Runner", "linkedEntity": "Run",
                  "config": { "stepOwner": { "type": "string", "default": "viewer" } },
                  "listens": [{ "event": "ASKED", "triggers": "RUN", "source": { "kind": "orbital", "orbital": "Main", "trait": "Writer" }, "key": "@payload.stage" }],
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }, { "name": "running" }],
                      "transitions": [{ "from": "ready", "to": "running", "event": "RUN", "effects": [["set", "@entity.note", "started"]] }] } }],
              "pages": host_pages }
        ]
    }))
    .unwrap()
}

fn runner_ops(schema: OrbitalSchema) -> Vec<String> {
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let mount = EventRequest { client_id: Some("tab".to_string()), mount: Some(Vec::new()), frames_protocol: 2, ..Default::default() };
    done(server.start("Main", mount).unwrap());
    let response = send(&server, EventRequest { frames_protocol: 2, ..request("SET_V", "tab", "v", "s1") });
    let ops = &delta(&response).ops;
    let of_runner = |frame: &str| frame.split('\u{1e}').next() == Some("Runner");
    let mut found = Vec::new();
    for op in ops {
        match op {
            FrameOp::State { frame, state } if of_runner(frame) => found.push(format!("state {state}")),
            FrameOp::Put { frame, .. } | FrameOp::Del { frame } if of_runner(frame) => found.push("frame".to_string()),
            FrameOp::Set { frames } if frames.iter().any(|(frame, _)| of_runner(frame)) => found.push("frame".to_string()),
            _ => {}
        }
    }
    assert!(ops.iter().any(|op| matches!(op, FrameOp::State { frame, .. } if frame == "Writer")), "control: the page's own state is sent: {ops:?}");
    found
}

fn boot_page() -> serde_json::Value {
    json!([{ "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "Runner" }] }])
}

#[test]
fn g_orbital_core_473_a_keyed_row_of_a_host_endpoint_orbital_never_reaches_the_client() {
    assert_eq!(runner_ops(keyed_host_schema(boot_page(), &[])), Vec::<String>::new());
}

#[test]
fn control_g_orbital_core_473_a_keyed_row_of_a_page_orbital_reaches_the_client() {
    let page = json!([{ "name": "Runs", "path": "/runs", "traits": [{ "ref": "Runner" }] }]);
    assert_eq!(runner_ops(keyed_host_schema(page, &[])), ["frame", "state running"]);
}

/// A route page that lists a host orbital's trait has the client run it, so the client's program keeps it
/// (`runs_on::client_program`) and its rows are the client's to know.
#[test]
fn control_g_orbital_core_473_a_keyed_row_of_a_host_trait_a_page_lists_reaches_the_client() {
    assert_eq!(runner_ops(keyed_host_schema(boot_page(), &["Runner"])), ["frame", "state running"]);
}

fn set_fields(fields: serde_json::Value) -> FrameOp {
    FrameOp::Set {
        frames: vec![("Writer".into(), from_json_value(&fields).unwrap())],
    }
}

/// EXEC-DIST-7: a page trait's frame is the one its own steps read, whatever `id` the row in it names; filed under that
/// id, the browser's next step reads defaults and carries them back over what the host wrote.
#[test]
fn a_frame_whose_row_names_an_id_is_the_frame_the_traits_own_step_reads() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set_fields(json!({ "id": "d1", "v": "one" }))])),
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(frame_of(&k)["v"], json!("one"));
    assert_eq!(frame_of(&k)["id"], json!("d1"));
}

#[test]
fn edge_a_frame_whose_row_has_an_empty_id_is_the_frame_the_traits_own_step_reads() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set_fields(json!({ "id": "", "v": "one" }))])),
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(frame_of(&k)["v"], json!("one"));
}

#[test]
fn edge_a_later_delta_without_the_id_lands_in_the_same_frame() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set_fields(json!({ "id": "d1", "v": "one" }))])),
        &HashSet::new(),
    )
    .unwrap();
    k.apply_server_response(&answer(versioned(1, 2, vec![set("w", "two")])), &HashSet::new())
        .unwrap();
    assert_eq!(frame_of(&k)["v"], json!("one"));
    assert_eq!(frame_of(&k)["w"], json!("two"));
}

#[test]
fn control_a_frame_without_an_id_is_the_frame_the_traits_own_step_reads() {
    let k = client();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![set_fields(json!({ "v": "one" }))])),
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(frame_of(&k)["v"], json!("one"));
}

/// EXEC-DIST-9: the program session's spellings (`$program` on the wire, the empty id in a host key) name no viewer, so
/// a client under one is refused at admission and never reads or writes the program session's records.
#[test]
fn a_client_named_for_the_program_session_is_refused_and_leaves_its_records_alone() {
    for reserved in ["$program", ""] {
        let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
        let program_before = server.kernel().program_turn().frames_since(0);
        let mount = EventRequest { client_id: Some(reserved.to_string()), mount: Some(Vec::new()), ..Default::default() };
        let refused = server.start("Main", mount).err().unwrap_or_else(|| panic!("a client named {reserved:?} was admitted"));
        assert!(refused.message.contains("reserved"), "{reserved:?}: {refused}");
        let write = server.start("Main", request("SET_V", reserved, "v", "stolen")).err();
        assert!(write.is_some(), "{reserved:?}: a write under the reserved id was admitted");
        assert_eq!(server.kernel().program_turn().frames_since(0), program_before, "{reserved:?}: the program session's frames moved");
    }
}

#[test]
fn control_an_ordinary_client_id_is_admitted_and_its_frames_are_its_own() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let wrote = send(&server, request("SET_V", "tab", "v", "mine"));
    assert_eq!(delta(&wrote).session.as_deref(), Some("tab"));
    assert!(server.kernel().program_turn().frames_since(0).is_none_or(|program| program.ops.iter().all(|op| !format!("{op:?}").contains("mine"))), "the tab's write reached the program session");
}

fn program_with_lazy_page() -> OrbitalSchema {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["lazyPages"] = json!([{ "path": "/later", "name": "LaterPage", "orbital": "Later", "orbRef": "lazy/Later.orb",
        "traits": [{ "name": "LaterView", "dispatchMode": "persistedAwaited", "embeds": [] }] }]);
    from_json_value(&program).unwrap()
}

fn later_program() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Later", "typeContractVersion": 1, "orbitals": [{
            "name": "Later",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "v", "type": "string" }] },
            "traits": [{ "name": "LaterView", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
            "pages": [{ "name": "LaterPage", "path": "/later", "traits": [{ "ref": "LaterView" }] }]
        }]
    }))
    .unwrap()
}

fn set_on(frame: &str, field: &str, value: &str) -> FrameOp {
    FrameOp::Set {
        frames: vec![(frame.into(), from_json_value(&json!({ field: value })).unwrap())],
    }
}

#[test]
fn g_cross_732_a_frame_of_a_lazy_page_not_loaded_here_waits_for_the_page_and_is_then_held() {
    let k = EmbeddedKernel::with_lazy_source(program_with_lazy_page(), "tab", Some(std::sync::Arc::new(orbital_core_runtime::HostReadLazy)), crate::support::SCHEDULER).unwrap();
    k.apply_server_response(&answer(versioned(0, 1, vec![set_on("LaterView", "v", "seen")])), &HashSet::new())
        .expect("the server ran the lazy page's listener; its frame is not refused");
    k.load_lazy_orbital("Later", later_program()).unwrap();
    let held = serde_json::to_value(k.kernel().program_turn().snapshot_trait("LaterView", None).entity).unwrap();
    assert_eq!(held["v"], json!("seen"), "the frame waited for its page: {held}");
}

fn held_later_frame(k: &EmbeddedKernel) -> serde_json::Value {
    serde_json::to_value(k.kernel().program_turn().snapshot_trait("LaterView", None).entity).unwrap()
}

fn later_program_with_states(states: &[&str]) -> OrbitalSchema {
    let mut program = serde_json::to_value(later_program()).unwrap();
    program["orbitals"][0]["traits"][0]["stateMachine"]["states"] =
        states.iter().enumerate().map(|(at, name)| json!({ "name": name, "isInitial": at == 0 })).collect();
    from_json_value(&program).unwrap()
}

fn client_with_lazy_page() -> EmbeddedKernel {
    EmbeddedKernel::with_lazy_source(program_with_lazy_page(), "tab", Some(std::sync::Arc::new(orbital_core_runtime::HostReadLazy)), crate::support::SCHEDULER).unwrap()
}

fn state_op(state: &str) -> FrameOp {
    FrameOp::State { frame: "LaterView".into(), state: state.into() }
}

// G-CROSS-1294: a server-run trait's state travels with its frame, so for a page not loaded here it waits as the frame does.
#[test]
fn g_cross_1294_the_state_of_a_lazy_page_not_loaded_here_waits_for_the_page_and_is_then_shown() {
    let k = client_with_lazy_page();
    k.apply_server_response(&answer(versioned(0, 1, vec![set_on("LaterView", "v", "seen"), state_op("open")])), &HashSet::new())
        .expect("the server ran the lazy page's trait; its state is not refused");
    k.load_lazy_orbital("Later", later_program_with_states(&["idle", "open"])).unwrap();
    assert_eq!(k.get_state("LaterView", None), "open", "the state waited for its page");
    assert_eq!(held_later_frame(&k)["v"], json!("seen"));
}

#[test]
fn g_cross_1294_a_waiting_state_the_loaded_page_does_not_declare_is_refused() {
    let k = client_with_lazy_page();
    k.apply_server_response(&answer(versioned(0, 1, vec![state_op("gone")])), &HashSet::new()).unwrap();
    k.load_lazy_orbital("Later", later_program_with_states(&["idle", "open"])).unwrap();
    assert_eq!(k.get_state("LaterView", None), "idle");
}

#[test]
fn g_cross_1294_a_snapshot_replaces_the_states_that_waited() {
    let k = client_with_lazy_page();
    k.apply_server_response(&answer(versioned(0, 1, vec![state_op("open")])), &HashSet::new()).unwrap();
    k.apply_server_response(&answer(versioned(0, 2, vec![FrameOp::Clear])), &HashSet::new()).unwrap();
    k.load_lazy_orbital("Later", later_program_with_states(&["idle", "open"])).unwrap();
    assert_eq!(k.get_state("LaterView", None), "idle", "the snapshot holds no state of it");
}

#[test]
fn control_g_cross_1294_the_state_of_a_trait_no_page_holds_is_still_refused() {
    let k = client_with_lazy_page();
    let refused = k.apply_server_response(&answer(versioned(0, 1, vec![FrameOp::State { frame: "Nobody".into(), state: "open".into() }])), &HashSet::new());
    assert!(refused.is_err(), "no loaded or pending page declares it");
}

#[test]
fn g_cross_1145_a_held_frame_that_does_not_fit_the_loaded_pages_entity_is_refused_after_the_load() {
    let k = EmbeddedKernel::with_lazy_source(program_with_lazy_page(), "tab", Some(std::sync::Arc::new(orbital_core_runtime::HostReadLazy)), crate::support::SCHEDULER).unwrap();
    k.apply_server_response(
        &answer(versioned(0, 1, vec![FrameOp::Set { frames: vec![("LaterView".into(), from_json_value(&json!({ "v": 5 })).unwrap())] }])),
        &HashSet::new(),
    )
    .expect("the page is pending, so its frame waits");
    k.load_lazy_orbital("Later", later_program()).unwrap();
    assert!(held_later_frame(&k).get("v").is_none_or(|v| v.is_null()), "the misfit frame was refused: {}", held_later_frame(&k));
    let next = k.apply_server_response(&answer(versioned(1, 2, Vec::new())), &HashSet::new()).expect("the next answer folds");
    let removals: Vec<&FrameOp> = next.response.frames.iter().flat_map(|delta| delta.ops.iter()).filter(|op| matches!(op, FrameOp::Del { frame } if frame == "LaterView")).collect();
    assert_eq!(removals.len(), 1, "the refused frame's removal never reached the painter: {:?}", next.response.frames);
}

#[test]
fn control_g_cross_1145_a_held_frame_that_fits_the_loaded_pages_entity_is_kept() {
    let k = EmbeddedKernel::with_lazy_source(program_with_lazy_page(), "tab", Some(std::sync::Arc::new(orbital_core_runtime::HostReadLazy)), crate::support::SCHEDULER).unwrap();
    k.apply_server_response(&answer(versioned(0, 1, vec![set_on("LaterView", "v", "fits")])), &HashSet::new()).unwrap();
    k.load_lazy_orbital("Later", later_program()).unwrap();
    assert_eq!(held_later_frame(&k)["v"], json!("fits"));
}

#[test]
fn control_a_frame_no_page_of_the_program_declares_is_still_refused() {
    let k = EmbeddedKernel::with_lazy_source(program_with_lazy_page(), "tab", Some(std::sync::Arc::new(orbital_core_runtime::HostReadLazy)), crate::support::SCHEDULER).unwrap();
    let refused = k.apply_server_response(&answer(versioned(0, 1, vec![set_on("Nowhere", "v", "x")])), &HashSet::new());
    assert!(refused.is_err(), "{refused:?}");
}

#[test]
fn a_dispatch_that_changed_nothing_answers_an_empty_delta_at_the_held_version() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let first = send(&server, request("SET_V", "tab", "v", "one"));
    let to = delta(&first).to;
    let repeat = send(&server, request("SET_V", "tab", "v", "one"));
    let repeat = delta(&repeat);
    assert_eq!((repeat.from, repeat.to), (to, to));
    assert!(repeat.ops.is_empty());
}
