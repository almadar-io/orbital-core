// EXEC-DIST-2: a `[client]` front that forwards an ask to a worker only the host runs (`*.FWD`, listed in
// `_metadata.serverListens` with an `any` source) leaves the forwarding step as a leg, also when the front was reached
// by another client trait's emit (std-kflow's dashboard → knowledge-paths-front → knowledge-paths).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};

fn kernel(server_source: serde_json::Value) -> RuntimeKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": {
            "event": "FWD_LIST", "triggers": "LIST", "source": server_source
        } }] },
        "orbitals": [{
            "name": "Dash",
            "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Grid", "linkedEntity": "Board", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }],
                    "transitions": [{ "from": "loading", "to": "loading", "event": "LOAD", "effects": [["emit", "ASK_LIST", { "key": "k1" }]] }]
                },
                "emits": [{ "event": "ASK_LIST", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Grid" }, { "ref": "Front" }] }]
        }, {
            "name": "PathFront",
            "entity": { "name": "FrontRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Front", "linkedEntity": "FrontRun", "dispatch": "client",
                "listens": [{ "event": "ASK_LIST", "triggers": "ASK_LIST", "source": { "kind": "any" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                    "transitions": [
                        { "from": "idle", "to": "busy", "event": "ASK_LIST", "effects": [["emit", "FWD_LIST", {}]] },
                        { "from": "idle", "to": "idle", "event": "POKE", "effects": [["emit", "FWD_LIST", {}]] }
                    ]
                },
                "emits": [{ "event": "FWD_LIST", "scope": "external" }]
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::client().register(schema)
}

fn any() -> serde_json::Value {
    json!({ "kind": "any" })
}

#[test]
fn a_client_front_seeded_directly_leaves_its_forward_as_a_leg() {
    let d = kernel(any())
        .dispatch_with_server_leg("PathFront", "Front", None, "POKE", Value::Null, Some("c1"))
        .unwrap();
    assert_eq!(d.server_legs.len(), 1, "{:?}", d.server_legs);
    assert_eq!(d.server_legs[0].target_trait.as_deref(), Some("Front"));
}

#[test]
fn a_client_front_reached_by_another_client_traits_emit_leaves_its_forward_as_a_leg() {
    let d = kernel(any())
        .dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1"))
        .unwrap();
    assert_eq!(d.server_legs.len(), 1, "{:?}", d.server_legs);
    assert_eq!(d.server_legs[0].target_trait.as_deref(), Some("Front"));
    assert_eq!(d.server_legs[0].event, "ASK_LIST");
}

#[test]
fn control_a_forward_no_server_orbital_hears_posts_nothing() {
    let d = kernel(json!({ "kind": "trait", "trait": "Elsewhere" }))
        .dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1"))
        .unwrap();
    assert!(d.server_legs.is_empty(), "{:?}", d.server_legs);
}

/// The kflow shape at mount: `Board` (`[client]`) asks from its INIT before `Desk` (`[client]`) mounts, so the ask is held
/// for Desk's INIT (EXEC-SEED-2); Desk's answer to it is a forward only the host hears.
fn held_schema(server_source: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": {
            "event": "FWD_MAP", "triggers": "MAP", "source": server_source
        } }] },
        "orbitals": [{
            "name": "Dash",
            "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Board", "linkedEntity": "Board", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }],
                    "transitions": [{ "from": "idle", "to": "asking", "event": "INIT", "effects": [["emit", "ASK_MAP", {}]] }]
                },
                "emits": [{ "event": "ASK_MAP", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Board" }] }]
        }, {
            "name": "DeskFront",
            "entity": { "name": "DeskRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Desk", "linkedEntity": "DeskRun", "dispatch": "client",
                "listens": [{ "event": "ASK_MAP", "triggers": "ASK_MAP", "source": { "kind": "any" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "busy", "event": "ASK_MAP", "effects": [["emit", "FWD_MAP", {}]] }
                    ]
                },
                "emits": [{ "event": "FWD_MAP", "scope": "external" }]
            }],
            "pages": [{ "name": "Desk", "path": "/desk", "traits": [{ "ref": "Desk" }] }]
        }]
    }))
    .unwrap()
}

fn held_kernel(server_source: serde_json::Value) -> RuntimeKernel {
    let kernel = crate::support::TestKernel::client().register(held_schema(server_source));
    kernel.mount_traits(["Board", "Desk"]);
    kernel
}

#[test]
fn a_held_ask_a_client_front_forwards_off_client_leaves_as_its_own_leg() {
    let kernel = held_kernel(any());
    let board = kernel
        .dispatch_with_server_leg("Dash", "Board", None, "INIT", Value::Null, Some("c1"))
        .unwrap();
    assert!(board.server_legs.is_empty(), "{:?}", board.server_legs);
    let desk = kernel
        .dispatch_with_server_leg("DeskFront", "Desk", None, "INIT", Value::Null, Some("c1"))
        .unwrap();
    let legs: Vec<(String, Option<String>, Option<String>)> = desk
        .server_legs
        .iter()
        .map(|l| {
            (
                l.event.clone(),
                l.target_trait.clone(),
                l.source_trait.clone(),
            )
        })
        .collect();
    assert!(
        legs.contains(&(
            "ASK_MAP".to_string(),
            Some("Desk".to_string()),
            Some("Board".to_string())
        )),
        "the forward must reach the host: {legs:?}"
    );
}

#[test]
fn control_a_held_ask_whose_forward_no_server_orbital_hears_posts_only_the_init_replay() {
    let kernel = held_kernel(json!({ "kind": "trait", "trait": "Elsewhere" }));
    kernel
        .dispatch_with_server_leg("Dash", "Board", None, "INIT", Value::Null, Some("c1"))
        .unwrap();
    let desk = kernel
        .dispatch_with_server_leg("DeskFront", "Desk", None, "INIT", Value::Null, Some("c1"))
        .unwrap();
    assert!(
        desk.server_legs.iter().all(|l| l.event != "ASK_MAP"),
        "{:?}",
        desk.server_legs
    );
}

fn mount_seed(t: &str) -> orbital_core_runtime::effects::MountSeed {
    orbital_core_runtime::effects::MountSeed {
        r#trait: t.to_string(),
        event: orbital_core_runtime::effects::LifecycleEvent::Init,
    }
}

fn mounted_desk_hops(server_source: serde_json::Value) -> Vec<(String, Option<String>)> {
    let k =
        orbital_core_runtime::embed::EmbeddedKernel::new(held_schema(server_source), "c1").unwrap();
    k.mount(vec!["Board".to_string(), "Desk".to_string()]);
    let mount = k
        .dispatch_mount(
            &[mount_seed("Board"), mount_seed("Desk")],
            None,
            Value::Null,
        )
        .unwrap();
    mount
        .hops
        .iter()
        .map(|h| (h.leg.event.clone(), h.leg.target_trait.clone()))
        .collect()
}

/// EXEC-DIST-2 at mount: the held ask a `[client]` front answers with an off-client forward is a hop of its own, never
/// taken for the front's INIT replay (the host never runs the held delivery).
#[test]
fn a_mount_posts_the_held_ask_a_client_front_forwards_off_client_as_a_hop() {
    let hops = mounted_desk_hops(any());
    assert!(
        hops.contains(&("ASK_MAP".to_string(), Some("Desk".to_string()))),
        "{hops:?}"
    );
}

#[test]
fn control_a_mount_whose_held_ask_reaches_no_server_orbital_posts_no_hop() {
    assert!(mounted_desk_hops(json!({ "kind": "trait", "trait": "Elsewhere" })).is_empty());
}

/// The kflow fold: the host answers the front's map ask (`MAP_RESULT`); the front's own `NEXT` then forwards its queued
/// list ask, which only the host hears.
fn fold_schema(server_source: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": {
            "event": "FWD_LIST", "triggers": "LIST", "source": server_source
        } }] },
        "orbitals": [{
            "name": "DeskFront",
            "entity": { "name": "DeskRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Desk", "linkedEntity": "DeskRun", "dispatch": "client",
                "listens": [{ "event": "MAP_RESULT", "triggers": "DONE", "source": { "kind": "any" } }],
                "stateMachine": {
                    "states": [{ "name": "busy", "isInitial": true }, { "name": "idle" }],
                    "transitions": [
                        { "from": "busy", "to": "idle", "event": "DONE", "effects": [["emit", "NEXT", {}]] },
                        { "from": "idle", "to": "busy", "event": "NEXT", "effects": [["emit", "FWD_LIST", {}]] }
                    ]
                },
                "emits": [{ "event": "NEXT" }, { "event": "FWD_LIST", "scope": "external" }]
            }],
            "pages": [{ "name": "Desk", "path": "/desk", "traits": [{ "ref": "Desk" }] }]
        }]
    }))
    .unwrap()
}

fn folded_legs(server_source: serde_json::Value) -> Vec<(String, Option<String>)> {
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(fold_schema(server_source), "c1").unwrap();
    k.mount(vec!["Desk".to_string()]);
    let answer = orbital_core_runtime::effects::response::EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![orbital_core_base::bus_event::EmittedEvent {
            event: "MAP_RESULT".to_string(),
            payload: None,
            source: Some(orbital_core_base::bus_event::BusEventSource {
                r#trait: Some("Lister".to_string()),
                orbital: Some("Paths".to_string()),
                ..Default::default()
            }),
        }],
        ..Default::default()
    };
    let applied = k.apply_server_response(&answer, &std::collections::HashSet::new()).unwrap();
    applied.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

/// EXEC-DIST-2 + EXEC-DIST-10: a fold step of a `[client]` trait whose own emit only the host hears is handed back as
/// a leg, or the queued ask never reaches the host.
#[test]
fn a_fold_hands_back_the_leg_a_client_fronts_own_forward_owes() {
    let legs = folded_legs(any());
    assert!(legs.contains(&("NEXT".to_string(), Some("Desk".to_string()))), "{legs:?}");
}

#[test]
fn control_a_fold_whose_forward_no_server_orbital_hears_hands_back_nothing() {
    assert!(folded_legs(json!({ "kind": "trait", "trait": "Elsewhere" })).is_empty());
}

fn wizard_server() -> orbital_core_runtime::embed::EmbeddedServer {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Steps",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Wizard", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "first", "isInitial": true }, { "name": "second" }, { "name": "done" }],
                    "transitions": [{ "from": "second", "to": "done", "event": "NEXT" }] } }] }]
    }))
    .unwrap();
    orbital_core_runtime::embed::EmbeddedServer::new(schema).unwrap()
}

fn carried_step(from: &str, event: &str) -> orbital_core_runtime::effects::response::TraitFrom {
    orbital_core_runtime::effects::response::TraitFrom { r#trait: "Wizard".to_string(), from: from.to_string(), event: Some(event.to_string()) }
}

fn replay(traits: Vec<orbital_core_runtime::effects::response::TraitFrom>) -> Option<String> {
    let request = orbital_core_runtime::effects::response::EventRequest {
        event: "NEXT".to_string(),
        target_trait: Some("Wizard".to_string()),
        traits: Some(traits),
        ..Default::default()
    };
    match wizard_server().start("Steps", request).unwrap() {
        orbital_core_runtime::embed::ServerProgress::Done(response) => response.states.get("Wizard").cloned(),
        _ => panic!("a lone request with no I/O settles at once"),
    }
}

/// EXEC-DIST-11: a client leg carries one entry per step a trait took; the replayed event starts from the entry of that
/// event, not from a later step's state.
#[test]
fn a_leg_replays_its_target_from_the_entry_of_the_replayed_event() {
    assert_eq!(replay(vec![carried_step("second", "NEXT"), carried_step("first", "LATER")]).as_deref(), Some("done"));
}

#[test]
fn control_a_leg_whose_only_entry_is_another_state_replays_from_it() {
    assert_eq!(replay(vec![carried_step("first", "NEXT")]).as_deref(), Some("first"));
}

/// The kflow lesson fold: a `[client]` listener of a host answer whose own step emits an ask only the host hears
/// (`GRAPH_LOADED` → `KNOWLEDGE_CONCEPT_DETAIL`). The host leaves that listener to the browser (EXEC-ENDPOINT-3a), so
/// the ask is the browser's to post; `direct` makes the listener's step emit it, else nothing it emits reaches the host.
fn direct_fold_legs(direct: bool) -> Vec<(String, Option<String>)> {
    let done_effects = if direct { json!([["emit", "FWD_LIST", {}]]) } else { json!([["emit", "NEXT", {}]]) };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": {
            "event": "FWD_LIST", "triggers": "LIST", "source": { "kind": "any" }
        } }] },
        "orbitals": [{
            "name": "DeskFront",
            "entity": { "name": "DeskRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Desk", "linkedEntity": "DeskRun", "dispatch": "client",
                "listens": [{ "event": "MAP_RESULT", "triggers": "DONE", "source": { "kind": "any" } }],
                "stateMachine": {
                    "states": [{ "name": "busy", "isInitial": true }, { "name": "idle" }],
                    "transitions": [
                        { "from": "busy", "to": "idle", "event": "DONE", "effects": done_effects },
                        { "from": "idle", "to": "idle", "event": "NEXT" }
                    ]
                },
                "emits": [{ "event": "NEXT" }, { "event": "FWD_LIST", "scope": "external" }]
            }],
            "pages": [{ "name": "Desk", "path": "/desk", "traits": [{ "ref": "Desk" }] }]
        }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1").unwrap();
    k.mount(vec!["Desk".to_string()]);
    let answer = orbital_core_runtime::effects::response::EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![orbital_core_base::bus_event::EmittedEvent {
            event: "MAP_RESULT".to_string(),
            payload: None,
            source: Some(orbital_core_base::bus_event::BusEventSource {
                r#trait: Some("Viewer".to_string()),
                orbital: Some("Paths".to_string()),
                ..Default::default()
            }),
        }],
        ..Default::default()
    };
    let applied = k.apply_server_response(&answer, &std::collections::HashSet::new()).unwrap();
    applied.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_fold_hands_back_the_ask_a_client_listener_of_a_host_answer_emits_itself() {
    let legs = direct_fold_legs(true);
    assert!(legs.contains(&("DONE".to_string(), Some("Desk".to_string()))), "{legs:?}");
}

#[test]
fn control_a_client_listener_of_a_host_answer_that_emits_nothing_off_client_hands_back_nothing() {
    assert!(direct_fold_legs(false).is_empty(), "{:?}", direct_fold_legs(false));
}

/// EXEC-DIST-2b: only the host knows the viewer. A step of a trait the browser does not own outright (not `[client]`)
/// whose guard reads `@user` is the host's to decide, so the browser posts it even when its effects are browser work
/// (a signed-in redirect: `INIT` when signed in → `navigate`). `guarded` adds the `@user` guard.
fn viewer_guard_legs(guarded: bool) -> Vec<(String, Option<String>)> {
    let init = if guarded {
        json!([{ "from": "idle", "to": "idle", "event": "INIT", "guard": ["!=", "@user.role", "anonymous"], "effects": [["navigate", "/home"]] },
               { "from": "idle", "to": "idle", "event": "INIT", "guard": ["=", "@user.role", "anonymous"] }])
    } else {
        json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["navigate", "/home"]] }])
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Landing",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "SignedIn", "linkedEntity": "View",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": init } }],
            "pages": [{ "name": "Landing", "path": "/", "traits": [{ "ref": "SignedIn" }] },
                      { "name": "Home", "path": "/home", "traits": [] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1").unwrap();
    let wire = k.dispatch("SignedIn", None, "INIT", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_browser_posts_a_step_whose_guard_reads_the_viewer() {
    let legs = viewer_guard_legs(true);
    assert!(legs.contains(&("INIT".to_string(), Some("SignedIn".to_string()))), "{legs:?}");
}

#[test]
fn control_a_step_that_reads_no_viewer_and_does_only_browser_work_posts_nothing() {
    assert!(viewer_guard_legs(false).is_empty(), "{:?}", viewer_guard_legs(false));
}

/// EXEC-DIST-2b on a listener: a `[client]` dock emits an ask that a host trait hears and decides on `@user` (a chat
/// keeper refusing an anonymous send). The browser has no viewer, so that listener's step is the host's to decide.
fn viewer_guard_listener_legs(guarded: bool) -> Vec<(String, Option<String>)> {
    let send = if guarded {
        json!([{ "from": "ready", "to": "ready", "event": "SEND", "guard": ["=", "@user.role", "anonymous"], "effects": [["emit", "SEND_REFUSED", {}]] },
               { "from": "ready", "to": "ready", "event": "SEND", "guard": ["!=", "@user.role", "anonymous"], "effects": [["emit", "SEND_TAKEN", {}]] }])
    } else {
        json!([{ "from": "ready", "to": "ready", "event": "SEND", "effects": [["emit", "SEND_TAKEN", {}]] }])
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Chat",
            "entity": { "name": "Talk", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Dock", "linkedEntity": "Talk", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "open", "isInitial": true }],
                    "transitions": [{ "from": "open", "to": "open", "event": "TYPE", "effects": [["emit", "ASK_SEND", {}]] }] },
                "emits": [{ "event": "ASK_SEND", "scope": "external" }] },
              { "name": "Keeper", "linkedEntity": "Talk",
                "listens": [{ "event": "ASK_SEND", "triggers": "SEND", "source": { "kind": "any" } }],
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": send },
                "emits": [{ "event": "SEND_REFUSED", "scope": "internal" }, { "event": "SEND_TAKEN", "scope": "internal" }] }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Dock" }, { "ref": "Keeper" }] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1").unwrap();
    let wire = k.dispatch("Dock", None, "TYPE", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_browser_posts_a_listener_step_whose_guard_reads_the_viewer() {
    let legs = viewer_guard_listener_legs(true);
    assert!(legs.contains(&("SEND".to_string(), Some("Keeper".to_string()))), "{legs:?}");
}

#[test]
fn control_a_listener_step_that_reads_no_viewer_and_only_emits_posts_nothing() {
    assert!(viewer_guard_listener_legs(false).is_empty(), "{:?}", viewer_guard_listener_legs(false));
}

/// The kflow delete shape (G-CROSS-894): a confirmation (`[optimistic]`) answers its own button, and a `[client]` grid
/// that listens to that answer asks a worker only the host hears. The grid's ask is server work of its own and leaves as
/// a leg beside the confirmation's, never dropped (EXEC-DIST-2).
fn confirmed_schema(server_source: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": {
            "event": "ASK_DELETE", "triggers": "DELETE", "source": server_source
        } }] },
        "orbitals": [{
            "name": "Dash",
            "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Confirm", "linkedEntity": "Board", "dispatch": "optimistic",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "CONFIRM", "effects": [["render-ui", "modal", null]] }]
                },
                "emits": [{ "event": "CONFIRM", "payloadSchema": [{ "name": "id", "type": "string" }] }]
            }, {
                "name": "Grid", "linkedEntity": "Board", "dispatch": "client",
                "listens": [{ "event": "CONFIRM", "triggers": "CONFIRMED", "source": { "kind": "trait", "trait": "Confirm" } }],
                "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "CONFIRMED", "effects": [["emit", "ASK_DELETE", { "graphId": "@payload.id" }]] }]
                },
                "emits": [{ "event": "ASK_DELETE", "scope": "external", "payloadSchema": [{ "name": "graphId", "type": "string" }] }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Confirm" }, { "ref": "Grid" }] }]
        }]
    }))
    .unwrap()
}

fn confirmed_legs(server_source: serde_json::Value) -> Vec<(String, Option<String>)> {
    let kernel = crate::support::TestKernel::client().register(confirmed_schema(server_source));
    kernel.mount_traits(["Confirm", "Grid"]);
    let payload: Value = from_json_value(&json!({ "id": "p1" })).unwrap();
    kernel
        .dispatch_with_server_leg("Dash", "Confirm", None, "CONFIRM", payload, Some("c1"))
        .unwrap()
        .server_legs
        .iter()
        .map(|l| (l.event.clone(), l.target_trait.clone()))
        .collect()
}

#[test]
fn a_client_traits_ask_heard_from_an_optimistic_step_leaves_as_its_own_leg() {
    let legs = confirmed_legs(any());
    assert!(legs.iter().any(|(_, target)| target.as_deref() == Some("Grid")), "the grid's ask must reach the host: {legs:?}");
}

#[test]
fn control_an_optimistic_step_whose_listener_asks_nothing_the_host_hears_leaves_only_its_own_leg() {
    let legs = confirmed_legs(json!({ "kind": "trait", "trait": "Elsewhere" }));
    assert!(legs.iter().all(|(_, target)| target.as_deref() != Some("Grid")), "{legs:?}");
}

fn confirmed_writing_legs(server_source: serde_json::Value) -> Vec<(String, Option<String>)> {
    let mut schema = serde_json::to_value(confirmed_schema(server_source)).unwrap();
    schema["orbitals"][0]["auxiliaryEntities"] = json!([{ "name": "Note", "persistence": "persistent", "collection": "notes", "fields": [{ "name": "id", "type": "string" }] }]);
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] =
        json!([["persist", "create", "Note", { "id": "@payload.id" }], ["render-ui", "modal", null]]);
    let kernel = crate::support::TestKernel::client().register(from_json_value(&schema).unwrap());
    kernel.mount_traits(["Confirm", "Grid"]);
    let payload: Value = from_json_value(&json!({ "id": "p1" })).unwrap();
    kernel
        .dispatch_with_server_leg("Dash", "Confirm", None, "CONFIRM", payload, Some("c1"))
        .unwrap()
        .server_legs
        .iter()
        .map(|l| (l.event.clone(), l.target_trait.clone()))
        .collect()
}

#[test]
fn a_client_traits_ask_heard_from_a_seed_the_host_replays_leaves_as_its_own_leg() {
    let legs = confirmed_writing_legs(any());
    assert!(legs.iter().any(|(_, target)| target.as_deref() == Some("Confirm")), "the seed's own write goes to the host: {legs:?}");
    assert!(legs.iter().any(|(_, target)| target.as_deref() == Some("Grid")), "the grid's ask must reach the host: {legs:?}");
}

#[test]
fn control_a_seed_the_host_replays_whose_listener_asks_nothing_the_host_hears_leaves_only_its_own_leg() {
    let legs = confirmed_writing_legs(json!({ "kind": "trait", "trait": "Elsewhere" }));
    assert!(legs.iter().all(|(_, target)| target.as_deref() != Some("Grid")), "{legs:?}");
}

/// EXEC-DIST-2: a `[client]` composer linked to a persistent entity clears its draft and emits a send that a host
/// trait persists (Project Friday chat, 2026-12-14: every message stored twice). The listener is the one leg; the
/// composer's own step is browser work and is never posted as a second leg the host replays into the same listener.
fn composer_send_legs(intrinsic_draft: bool, emit: bool) -> Vec<(String, Option<String>)> {
    let draft = if intrinsic_draft {
        json!({ "name": "draft", "type": "string", "intrinsic": true })
    } else {
        json!({ "name": "draft", "type": "string" })
    };
    let mut effects = vec![json!(["set", "@entity.draft", ""])];
    if emit {
        effects.insert(0, json!(["emit", "SEND_MESSAGE", { "content": "@entity.draft" }]));
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Chat",
            "entity": { "name": "Message", "persistence": "persistent", "collection": "messages",
                "fields": [{ "name": "id", "type": "string" }, { "name": "content", "type": "string" }, draft] },
            "traits": [{ "name": "Composer", "linkedEntity": "Message", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "SEND", "effects": effects }] },
                "emits": [{ "event": "SEND_MESSAGE", "scope": "internal" }] },
              { "name": "Persistor", "linkedEntity": "Message",
                "listens": [{ "event": "SEND_MESSAGE", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Composer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "DO_CREATE",
                        "effects": [["persist", "create", "Message", { "content": "@payload.content" }]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Composer" }, { "ref": "Persistor" }] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1").unwrap();
    let wire = k.dispatch("Composer", None, "SEND", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_client_composer_send_leaves_only_its_persisting_listener_as_a_leg() {
    for intrinsic in [true, false] {
        let legs = composer_send_legs(intrinsic, true);
        assert_eq!(legs, vec![("DO_CREATE".to_string(), Some("Persistor".to_string()))], "intrinsic draft {intrinsic}");
    }
}

#[test]
fn control_a_client_composer_that_only_clears_its_draft_posts_nothing() {
    for intrinsic in [true, false] {
        assert!(composer_send_legs(intrinsic, false).is_empty(), "intrinsic draft {intrinsic}");
    }
}

/// EXEC-DIST-2: a browser that holds only a lazy page's record hears its host traits' listens as left out of the client;
/// once that page's program is registered, those listeners are the client's own, so a `[client]` composer's send to the
/// page's persistor leaves once, as the persistor's leg, never also as a replay of the composer that the host cascades
/// into the same persistor (Project Friday chat, 2026-12-14: every message stored twice). Control: `client_lazy_server_listen::g_cross_732_…_unloaded_lazy_page_hears_is_left_as_a_leg`.
fn lazy_chat_send_legs() -> Vec<(String, Option<String>)> {
    let base: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Shell", "entity": { "name": "Nav", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [], "pages": [] }],
        "lazyPages": [{ "orbital": "Chat", "path": "/chat", "orbRef": "lazy/Chat.orb", "traits": [
            { "name": "Composer", "dispatchMode": "hybridClientOnly", "listens": [] },
            { "name": "Persistor", "dispatchMode": "persistedAwaited", "listens": [{ "event": "SEND_MESSAGE", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Composer" } }] }
        ] }]
    }))
    .unwrap();
    let chat: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Chat",
            "entity": { "name": "Message", "persistence": "persistent", "collection": "messages",
                "fields": [{ "name": "id", "type": "string" }, { "name": "content", "type": "string" }] },
            "traits": [{ "name": "Composer", "linkedEntity": "Message", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "SEND", "effects": [["emit", "SEND_MESSAGE", { "content": "hi" }]] }] },
                "emits": [{ "event": "SEND_MESSAGE", "scope": "external" }] },
              { "name": "Persistor", "linkedEntity": "Message",
                "listens": [{ "event": "SEND_MESSAGE", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Composer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "DO_CREATE",
                        "effects": [["persist", "create", "Message", { "content": "@payload.content" }]] }] } }],
            "pages": [{ "name": "Chat", "path": "/chat", "traits": [{ "ref": "Composer" }, { "ref": "Persistor" }] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(base, "c1").unwrap();
    k.register_lazy(chat).unwrap();
    let wire = k.dispatch("Composer", None, "SEND", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_registered_lazy_pages_client_send_leaves_once_as_its_persistors_leg() {
    assert_eq!(lazy_chat_send_legs(), vec![("DO_CREATE".to_string(), Some("Persistor".to_string()))]);
}

