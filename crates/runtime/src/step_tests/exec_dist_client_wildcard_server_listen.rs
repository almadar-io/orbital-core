// EXEC-DIST-2: a `[client]` front that forwards an ask to a worker only the host runs (`*.FWD`, listed in
// `_metadata.serverListens` with an `any` source) leaves the forwarding step as a leg, also when the front was reached
// by another client trait's emit (std-kflow's dashboard → knowledge-paths-front → knowledge-paths).
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};

fn kernel(server_source: serde_json::Value) -> std::sync::Arc<RuntimeKernel> {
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
    let d = kernel(any()).program_turn()
        .dispatch_with_server_leg("PathFront", "Front", None, "POKE", Value::Null, Some("c1"))
        .unwrap();
    assert_eq!(d.server_legs.len(), 1, "{:?}", d.server_legs);
    assert_eq!(d.server_legs[0].target_trait.as_deref(), Some("Front"));
}

#[test]
fn a_client_front_reached_by_another_client_traits_emit_leaves_its_forward_as_a_leg() {
    let d = kernel(any()).program_turn()
        .dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1"))
        .unwrap();
    assert_eq!(d.server_legs.len(), 1, "{:?}", d.server_legs);
    assert_eq!(d.server_legs[0].target_trait.as_deref(), Some("Front"));
    assert_eq!(d.server_legs[0].event, "ASK_LIST");
}

#[test]
fn control_a_forward_no_server_orbital_hears_posts_nothing() {
    let d = kernel(json!({ "kind": "trait", "trait": "Elsewhere" })).program_turn()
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

fn held_kernel(server_source: serde_json::Value) -> std::sync::Arc<RuntimeKernel> {
    let kernel = crate::support::TestKernel::client().register(held_schema(server_source));
    kernel.program_turn().mount_traits(["Board", "Desk"]);
    kernel
}

#[test]
fn a_held_ask_a_client_front_forwards_off_client_leaves_as_its_own_leg() {
    let kernel = held_kernel(any());
    let board = kernel.program_turn()
        .dispatch_with_server_leg("Dash", "Board", None, "INIT", Value::Null, Some("c1"))
        .unwrap();
    assert!(board.server_legs.is_empty(), "{:?}", board.server_legs);
    let desk = kernel.program_turn()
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
        legs.iter().any(|(_, target, _)| target.as_deref() == Some("Desk")),
        "the forward must reach the host as a leg of the `[client]` front: {legs:?}"
    );
}

#[test]
fn control_a_held_ask_whose_forward_no_server_orbital_hears_posts_only_the_init_replay() {
    let kernel = held_kernel(json!({ "kind": "trait", "trait": "Elsewhere" }));
    kernel.program_turn()
        .dispatch_with_server_leg("Dash", "Board", None, "INIT", Value::Null, Some("c1"))
        .unwrap();
    let desk = kernel.program_turn()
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

fn mounted_desk_posts(server_source: serde_json::Value) -> Vec<(String, Option<String>)> {
    let k =
        orbital_core_runtime::embed::EmbeddedKernel::new(held_schema(server_source), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Board".to_string(), "Desk".to_string()]).unwrap();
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
        .chain(mount.legs.iter().map(|l| (l.leg.event.clone(), l.leg.target_trait.clone())))
        .collect()
}

/// EXEC-DIST-2 at mount: the held ask a `[client]` front answers with an off-client forward is server work of the
/// front's own step, so the mount posts the front to the host.
#[test]
fn a_mount_posts_the_held_ask_a_client_front_forwards_off_client() {
    let posts = mounted_desk_posts(any());
    assert!(posts.iter().any(|(_, target)| target.as_deref() == Some("Desk")), "{posts:?}");
}

#[test]
fn control_a_mount_whose_held_ask_reaches_no_server_orbital_posts_nothing() {
    assert!(mounted_desk_posts(json!({ "kind": "trait", "trait": "Elsewhere" })).is_empty());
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
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(fold_schema(server_source), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Desk".to_string()]).unwrap();
    let answer = orbital_core_runtime::effects::response::EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![orbital_core_base::bus_event::EmittedEvent { external: None,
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
    orbital_core_runtime::embed::EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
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
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Desk".to_string()]).unwrap();
    let answer = orbital_core_runtime::effects::response::EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![orbital_core_base::bus_event::EmittedEvent { external: None,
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
fn viewer_guard_legs(guarded: bool, dispatch: &str) -> Vec<(String, Option<String>)> {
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
            "traits": [{ "name": "SignedIn", "linkedEntity": "View", "dispatch": dispatch,
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": init } }],
            "pages": [{ "name": "Landing", "path": "/", "traits": [{ "ref": "SignedIn" }] },
                      { "name": "Home", "path": "/home", "traits": [] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    let wire = k.dispatch("SignedIn", None, "INIT", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_browser_posts_a_step_whose_guard_reads_the_viewer() {
    let legs = viewer_guard_legs(true, "server");
    assert!(legs.contains(&("INIT".to_string(), Some("SignedIn".to_string()))), "{legs:?}");
}

#[test]
fn a_browser_posts_a_server_step_even_when_it_reads_no_viewer_because_the_host_holds_its_state() {
    let legs = viewer_guard_legs(false, "server");
    assert_eq!(legs, vec![("INIT".to_string(), Some("SignedIn".to_string()))]);
}

#[test]
fn control_a_step_that_reads_no_viewer_and_does_only_browser_work_posts_nothing() {
    assert!(viewer_guard_legs(false, "client").is_empty(), "{:?}", viewer_guard_legs(false, "client"));
}

/// EXEC-DIST-2b on a listener: a `[client]` dock emits an ask that a host trait hears and decides on `@user` (a chat
/// keeper refusing an anonymous send). The browser has no viewer, so that listener's step is the host's to decide.
fn viewer_guard_listener_legs(guarded: bool) -> Vec<(String, Option<String>)> {
    viewer_guard_listener_legs_with(guarded, None)
}

/// `keeper` is the keeper's declared dispatch mode.
fn viewer_guard_listener_legs_with(guarded: bool, keeper: Option<&str>) -> Vec<(String, Option<String>)> {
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
              { "name": "Keeper", "linkedEntity": "Talk", "dispatch": keeper,
                "listens": [{ "event": "ASK_SEND", "triggers": "SEND", "source": { "kind": "any" } }],
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": send },
                "emits": [{ "event": "SEND_REFUSED", "scope": "internal" }, { "event": "SEND_TAKEN", "scope": "internal" }] }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Dock" }, { "ref": "Keeper" }] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    let wire = k.dispatch("Dock", None, "TYPE", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_browser_posts_a_listener_step_whose_guard_reads_the_viewer() {
    let legs = viewer_guard_listener_legs(true);
    assert!(legs.contains(&("SEND".to_string(), Some("Keeper".to_string()))), "{legs:?}");
}

/// G-CROSS-862: an unguarded server-run keeper is still the host's to decide, since the host owns its state; a `[client]`
/// keeper that reads no viewer stays in the browser and posts nothing.
#[test]
fn control_a_listener_step_that_reads_no_viewer_and_only_emits_is_the_hosts_when_server_run() {
    let legs = viewer_guard_listener_legs(false);
    assert_eq!(legs, vec![("SEND".to_string(), Some("Keeper".to_string()))]);
    let client_keeper = viewer_guard_listener_legs_with(false, Some("client"));
    assert!(client_keeper.is_empty(), "{client_keeper:?}");
}

/// What a browser applies of its own for a step the host decides on the viewer: the traits whose `navigate` it
/// painted, and the legs it posted. `guarded` makes the anonymous arm (the one a browser, which has no viewer, takes) the
/// step that navigates.
fn viewer_guard_navigations(guarded: bool, dispatch: &str) -> (Vec<String>, Vec<(String, Option<String>)>) {
    let init = if guarded {
        json!([{ "from": "idle", "to": "idle", "event": "INIT", "guard": ["=", "@user.role", "anonymous"], "effects": [["navigate", "/welcome"]] },
               { "from": "idle", "to": "idle", "event": "INIT", "guard": ["!=", "@user.role", "anonymous"], "effects": [["navigate", "/home"]] }])
    } else {
        json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["navigate", "/welcome"]] }])
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Landing",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "SignedIn", "linkedEntity": "View", "dispatch": dispatch,
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": init } }],
            "pages": [{ "name": "Landing", "path": "/", "traits": [{ "ref": "SignedIn" }] },
                      { "name": "Home", "path": "/home", "traits": [] },
                      { "name": "Welcome", "path": "/welcome", "traits": [] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    let wire = k.dispatch("SignedIn", None, "INIT", Value::Null).unwrap();
    let navigated = navigated_by(&wire.response);
    let legs = wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect();
    (navigated, legs)
}

fn navigated_by(response: &orbital_core_runtime::effects::response::EventResponse) -> Vec<String> {
    response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter(|e| serde_json::to_value(&e.effect).is_ok_and(|v| v[0] == "navigate"))
        .map(|e| e.trait_name.clone())
        .collect()
}

#[test]
fn a_browser_that_posts_a_step_whose_guard_reads_the_viewer_applies_none_of_its_navigation() {
    let (navigated, legs) = viewer_guard_navigations(true, "server");
    assert!(legs.contains(&("INIT".to_string(), Some("SignedIn".to_string()))), "{legs:?}");
    assert!(navigated.is_empty(), "{navigated:?}");
}

#[test]
fn control_a_step_that_reads_no_viewer_keeps_its_own_navigation_in_the_browser() {
    let (navigated, legs) = viewer_guard_navigations(false, "client");
    assert!(legs.is_empty(), "{legs:?}");
    assert_eq!(navigated, vec!["SignedIn".to_string()]);
}

/// The listener twin: a `[client]` dock's ask is heard by a host keeper that decides on `@user`; the keeper's anonymous
/// arm navigates (a refusal's redirect), a keeper that reads no viewer navigates the same way.
fn viewer_guard_listener_navigations(guarded: bool, keeper: Option<&str>) -> (Vec<String>, Vec<(String, Option<String>)>) {
    let send = if guarded {
        json!([{ "from": "ready", "to": "ready", "event": "SEND", "guard": ["=", "@user.role", "anonymous"], "effects": [["navigate", "/signin"]] },
               { "from": "ready", "to": "ready", "event": "SEND", "guard": ["!=", "@user.role", "anonymous"], "effects": [["emit", "SEND_TAKEN", {}]] }])
    } else {
        json!([{ "from": "ready", "to": "ready", "event": "SEND", "effects": [["navigate", "/signin"], ["emit", "SEND_TAKEN", {}]] }])
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Chat",
            "entity": { "name": "Talk", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Dock", "linkedEntity": "Talk", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "open", "isInitial": true }],
                    "transitions": [{ "from": "open", "to": "open", "event": "TYPE", "effects": [["emit", "ASK_SEND", {}]] }] },
                "emits": [{ "event": "ASK_SEND", "scope": "external" }] },
              { "name": "Keeper", "linkedEntity": "Talk", "dispatch": keeper,
                "listens": [{ "event": "ASK_SEND", "triggers": "SEND", "source": { "kind": "any" } }],
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": send },
                "emits": [{ "event": "SEND_TAKEN", "scope": "internal" }] }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Dock" }, { "ref": "Keeper" }] },
                      { "name": "Signin", "path": "/signin", "traits": [] }] }]
    }))
    .unwrap();
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
    let wire = k.dispatch("Dock", None, "TYPE", Value::Null).unwrap();
    let navigated = navigated_by(&wire.response);
    let legs = wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect();
    (navigated, legs)
}

#[test]
fn a_browser_that_posts_a_listener_step_whose_guard_reads_the_viewer_applies_none_of_its_navigation() {
    let (navigated, legs) = viewer_guard_listener_navigations(true, None);
    assert!(legs.contains(&("SEND".to_string(), Some("Keeper".to_string()))), "{legs:?}");
    assert!(navigated.is_empty(), "{navigated:?}");
}

#[test]
fn control_a_server_listener_step_that_reads_no_viewer_is_the_hosts_and_applies_none_of_its_navigation() {
    let (navigated, legs) = viewer_guard_listener_navigations(false, None);
    assert_eq!(legs, vec![("SEND".to_string(), Some("Keeper".to_string()))]);
    assert!(navigated.is_empty(), "{navigated:?}");
}

#[test]
fn control_a_client_listener_step_keeps_its_own_navigation_in_the_browser() {
    let (navigated, legs) = viewer_guard_listener_navigations(false, Some("client"));
    assert!(legs.is_empty(), "{legs:?}");
    assert_eq!(navigated, vec!["Keeper".to_string()]);
}

/// The kflow delete shape (G-CROSS-894): a confirmation (`[client]`) answers its own button, and a `[client]` grid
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
                "name": "Confirm", "linkedEntity": "Board", "dispatch": "client",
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
    kernel.program_turn().mount_traits(["Confirm", "Grid"]);
    let payload: Value = from_json_value(&json!({ "id": "p1" })).unwrap();
    kernel.program_turn()
        .dispatch_with_server_leg("Dash", "Confirm", None, "CONFIRM", payload, Some("c1"))
        .unwrap()
        .server_legs
        .iter()
        .map(|l| (l.event.clone(), l.target_trait.clone()))
        .collect()
}

#[test]
fn a_client_traits_ask_heard_from_a_client_step_leaves_as_its_own_leg() {
    let legs = confirmed_legs(any());
    assert!(legs.iter().any(|(_, target)| target.as_deref() == Some("Grid")), "the grid's ask must reach the host: {legs:?}");
}

#[test]
fn control_a_client_step_whose_listener_asks_nothing_the_host_hears_leaves_only_its_own_leg() {
    let legs = confirmed_legs(json!({ "kind": "trait", "trait": "Elsewhere" }));
    assert!(legs.iter().all(|(_, target)| target.as_deref() != Some("Grid")), "{legs:?}");
}

fn confirmed_writing_legs(server_source: serde_json::Value) -> Vec<(String, Option<String>)> {
    let mut schema = serde_json::to_value(confirmed_schema(server_source)).unwrap();
    schema["orbitals"][0]["auxiliaryEntities"] = json!([{ "name": "Note", "persistence": "persistent", "collection": "notes", "fields": [{ "name": "id", "type": "string" }] }]);
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] =
        json!([["persist", "create", "Note", { "id": "@payload.id" }], ["render-ui", "modal", null]]);
    let kernel = crate::support::TestKernel::client().register(from_json_value(&schema).unwrap());
    kernel.program_turn().mount_traits(["Confirm", "Grid"]);
    let payload: Value = from_json_value(&json!({ "id": "p1" })).unwrap();
    kernel.program_turn()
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
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap();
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
        "lazyPages": [{ "orbital": "Chat", "name": "Chat", "path": "/chat", "orbRef": "lazy/Chat.orb", "traits": [
            { "name": "Composer", "dispatchMode": "hybridClientOnly", "listens": [], "embeds": [] },
            { "name": "Persistor", "dispatchMode": "persistedAwaited", "embeds": [],"listens": [{ "event": "SEND_MESSAGE", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Composer" } }] }
        ] }]
    }))
    .unwrap();
    let chat: OrbitalSchema = from_json_value(&json!({
        "name": "Chat", "typeContractVersion": 1,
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
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(base, "c1", crate::support::SCHEDULER).unwrap();
    k.register_lazy(chat).unwrap();
    let wire = k.dispatch("Composer", None, "SEND", Value::Null).unwrap();
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

#[test]
fn a_registered_lazy_pages_client_send_leaves_once_as_its_persistors_leg() {
    assert_eq!(lazy_chat_send_legs(), vec![("DO_CREATE".to_string(), Some("Persistor".to_string()))]);
}

/// `schema` with the orbital its server listens name still carried, for its entity, with none of its traits.
fn with_the_listening_orbital_as_a_shell(mut schema: OrbitalSchema) -> OrbitalSchema {
    let shell: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Paths", "entity": { "name": "Path", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] }]
    }))
    .unwrap();
    schema.orbitals.extend(shell.orbitals.iter().cloned());
    schema
}

fn mounted_board_legs(asker: &str) -> Vec<String> {
    let mut schema = held_schema(any());
    let stated: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [],
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": { "event": "ASK_MAP", "triggers": "MAP", "source": { "kind": "orbital", "orbital": "Dash", "trait": asker } } }] }
    }))
    .unwrap();
    schema.metadata = stated.metadata;
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(with_the_listening_orbital_as_a_shell(schema), "c1", crate::support::SCHEDULER).unwrap();
    k.mount(vec!["Board".to_string()]).unwrap();
    let mount = k.dispatch_mount(&[mount_seed("Board")], None, Value::Null).unwrap();
    mount.legs.iter().flat_map(|l| l.leg.mount.iter().flatten().map(|s| s.r#trait.clone())).chain(mount.hops.iter().filter_map(|h| h.leg.target_trait.clone())).collect()
}

/// EXEC-DIST-2 (G-CROSS-1316): a dev sign-in list asks from its INIT, and the people orbital that hears it is carried
/// without its boot traits. The program states those listens itself, so carrying the orbital does not take them away.
#[test]
fn a_mount_posts_an_ask_heard_by_a_server_trait_of_an_orbital_carried_as_a_shell() {
    assert_eq!(mounted_board_legs("Board"), ["Board"]);
}

#[test]
fn control_an_ask_no_trait_of_the_carried_shell_hears_posts_nothing() {
    assert!(mounted_board_legs("Elsewhere").is_empty());
}

/// A `[client]` front whose ask only a keyed server trait hears: of a kept orbital, or of one left out.
fn keyed_schema(kept: bool, key: Option<&str>) -> OrbitalSchema {
    let mut listen = json!({ "event": "ASK_TOUCH", "triggers": "TOUCH", "source": { "kind": "any" } });
    if let Some(key) = key {
        listen["key"] = json!(key);
    }
    let mut orbitals = vec![json!({
        "name": "Dash",
        "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{
            "name": "Grid", "linkedEntity": "Board", "dispatch": "client",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LOAD", "effects": [["emit", "ASK_TOUCH", { "key": "k1" }]] }]
            },
            "emits": [{ "event": "ASK_TOUCH", "scope": "external" }]
        }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Grid" }] }]
    })];
    let mut schema = json!({ "name": "App", "typeContractVersion": 1 });
    if kept {
        orbitals.push(json!({
            "name": "Social",
            "entity": { "name": "SocialRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Facade", "linkedEntity": "SocialRun",
                "listens": [listen],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "touched" }],
                    "transitions": [{ "from": "idle", "to": "touched", "event": "TOUCH" }]
                }
            }]
        }));
        orbitals[1]["pages"] = json!([{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Facade" }] }]);
    } else {
        schema["_metadata"] = json!({ "serverListens": [{ "orbital": "Social", "listen": listen }] });
    }
    schema["orbitals"] = json!(orbitals);
    from_json_value(&schema).unwrap()
}

fn keyed_kernel_of(kernel: crate::support::TestKernel) -> std::sync::Arc<RuntimeKernel> {
    kernel.register(keyed_schema(true, Some("@payload.key")))
}

fn keyed_legs(kept: bool, key: Option<&str>) -> Vec<(String, Option<String>)> {
    legs_of_load(&crate::support::TestKernel::client().register(keyed_schema(kept, key)))
}

fn legs_of_load(kernel: &std::sync::Arc<RuntimeKernel>) -> Vec<(String, Option<String>)> {
    kernel
        .program_turn()
        .dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1"))
        .unwrap()
        .server_legs
        .iter()
        .map(|leg| (leg.event.clone(), leg.target_trait.clone()))
        .collect()
}

#[test]
fn a_client_emit_only_a_keyed_server_listener_of_a_kept_orbital_hears_is_posted_once() {
    assert_eq!(keyed_legs(true, Some("@payload.key")), vec![("TOUCH".to_string(), Some("Facade".to_string()))]);
}

#[test]
fn an_emit_a_keyed_and_an_unkeyed_server_listener_hear_is_posted_to_each_once() {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    let mut second = schema["orbitals"][1]["traits"][0].clone();
    second["name"] = json!("Plain");
    second["listens"][0].as_object_mut().unwrap().remove("key");
    schema["orbitals"][1]["traits"].as_array_mut().unwrap().push(second);
    let kernel = crate::support::TestKernel::client().register(from_json_value(&schema).unwrap());
    assert_eq!(legs_of_load(&kernel), ["Facade", "Plain"].map(|name| ("TOUCH".to_string(), Some(name.to_string()))));
}

#[test]
fn two_messages_to_one_keyed_server_listener_are_two_legs() {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = json!([["emit", "ASK_TOUCH", { "key": "k1" }], ["emit", "ASK_TOUCH", { "key": "k2" }]]);
    let kernel = crate::support::TestKernel::client().register(from_json_value(&schema).unwrap());
    assert_eq!(legs_of_load(&kernel).len(), 2);
}

/// `keyed_schema` whose `Grid` runs `effects` on LOAD and whose `Facade` hears by `listens`.
fn keyed_program(effects: serde_json::Value, listens: serde_json::Value) -> OrbitalSchema {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = effects;
    schema["orbitals"][1]["traits"][0]["listens"] = listens;
    schema["orbitals"][1]["traits"][0]["stateMachine"]["transitions"] = json!([
        { "from": "idle", "to": "touched", "event": "TOUCH" }, { "from": "touched", "to": "touched", "event": "TOUCH" }
    ]);
    from_json_value(&schema).unwrap()
}

/// The legs a LOAD leaves, and how often each row of `Facade` steps when a host running `served` is handed them.
fn rows_stepped(browser: OrbitalSchema, served: OrbitalSchema) -> (usize, Vec<Option<String>>) {
    let kernel = crate::support::TestKernel::client().register(browser);
    let legs = kernel.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs;
    let host = crate::embed::EmbeddedServer::new(served, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let mut stepped = Vec::new();
    for leg in &legs {
        let orbital = if leg.target_trait.as_deref() == Some("Grid") { "Dash" } else { "Social" };
        let crate::embed::ServerProgress::Done(answer) = host.start(orbital, leg.clone()).unwrap() else { panic!("no host ask") };
        assert!(answer.success, "{answer:?}");
        let count = answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count();
        let row = leg.delivery.as_ref().map(|sent| sent.clone().resolved(leg.payload.as_ref())).and_then(|sent| sent.payload).and_then(|sent| sent.get("key").and_then(Value::as_str).map(str::to_string));
        stepped.extend(std::iter::repeat_n(row, count));
    }
    (legs.len(), stepped)
}

fn touched(host: &OrbitalSchema, keys: &[&str]) -> (usize, Vec<Option<String>>) {
    let (legs, rows) = rows_stepped(host.clone(), host.clone());
    assert_eq!(rows, keys.iter().map(|key| Some(key.to_string())).collect::<Vec<_>>());
    (legs, rows)
}

/// A browser's `ASK_TOUCH` posted to a host whose `Facade` hears it through `listens`, its `TOUCH` requiring a number
/// `n`: what the host answered, `Facade`'s state on the row, and whether the row `k1` was made.
fn posted_mapped(mut listens: serde_json::Value, key: Option<&str>) -> (String, Option<String>, bool) {
    for listen in listens.as_array_mut().unwrap() {
        listen["event"] = json!("ASK_TOUCH");
        listen["triggers"] = json!("TOUCH");
        listen["source"] = json!({ "kind": "any" });
        if let Some(key) = key {
            listen["key"] = json!(key);
        }
    }
    let mut schema = serde_json::to_value(keyed_program(json!([["emit", "ASK_TOUCH", { "key": "k1" }]]), listens)).unwrap();
    schema["orbitals"][1]["traits"][0]["stateMachine"]["events"] =
        json!([{ "key": "TOUCH", "name": "Touch", "payloadSchema": [{ "name": "n", "type": "number", "required": true }] }]);
    let program: OrbitalSchema = from_json_value(&schema).unwrap();
    let browser = crate::support::TestKernel::client().register(program.clone());
    let mut legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs;
    assert_eq!(legs.len(), 1);
    let host = crate::embed::EmbeddedServer::new(program, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let answered = match host.start("Social", legs.remove(0)) {
        Ok(crate::embed::ServerProgress::Done(answer)) => format!("{answer:?}"),
        Ok(_) => panic!("no host ask"),
        Err(error) => format!("{error:?}"),
    };
    let row = key.map(|_| "k1");
    let state = host.kernel().program_turn().get_state("Facade", row).map(|held| held.current_state.to_string());
    let made = host.kernel().entity_source().find("SocialRun", "k1").unwrap().is_some();
    (answered, state, made)
}

#[test]
fn a_posted_delivery_the_server_cannot_map_is_refused_by_name_and_makes_no_row() {
    for key in [None, Some("@payload.key")] {
        let (answered, state, made) = posted_mapped(json!([{ "payloadMapping": { "n": ["+", 1, "x"] } }]), key);
        assert!(answered.contains("mapping-failed") && answered.contains("`n`"), "per {key:?}: {answered}");
        assert_ne!(state.as_deref(), Some("touched"), "per {key:?}");
        assert!(!made, "per {key:?}");
    }
}

#[test]
fn control_a_posted_delivery_its_guard_refuses_is_not_refused_for_its_mapping() {
    for key in [None, Some("@payload.key")] {
        let listens = json!([{ "guard": ["=", "@payload.key", "no"], "payloadMapping": { "n": ["+", 1, "x"] } }]);
        let (answered, state, made) = posted_mapped(listens, key);
        assert!(!answered.contains("mapping-failed"), "per {key:?}: {answered}");
        assert_ne!(state.as_deref(), Some("touched"), "per {key:?}");
        assert!(!made, "per {key:?}");
    }
}

#[test]
fn a_posted_delivery_is_judged_and_mapped_by_the_listen_whose_when_admits_it() {
    for key in [None, Some("@payload.key")] {
        let listens = json!([
            { "guard": ["=", "@payload.key", "no"], "payloadMapping": { "n": ["+", 1, "x"] } },
            { "payloadMapping": { "n": 1 } }
        ]);
        let (answered, state, _) = posted_mapped(listens, key);
        assert_eq!(state.as_deref(), Some("touched"), "per {key:?}: {answered}");
    }
}

#[test]
fn a_posted_delivery_is_checked_on_what_the_server_maps() {
    for key in [None, Some("@payload.key")] {
        let (answered, state, made) = posted_mapped(json!([{ "payloadMapping": { "n": "one" } }]), key);
        assert!(answered.contains("Payload validation failed"), "per {key:?}: {answered}");
        assert_ne!(state.as_deref(), Some("touched"), "per {key:?}");
        assert!(!made, "per {key:?}");
    }
}

#[test]
fn control_a_posted_delivery_that_maps_steps_its_listener() {
    for key in [None, Some("@payload.key")] {
        let (answered, state, _) = posted_mapped(json!([{ "payloadMapping": { "n": 1 } }]), key);
        assert_eq!(state.as_deref(), Some("touched"), "per {key:?}: {answered}");
    }
}

/// The host names the row from what was sent, so a mapping that leaves the key out does not make two messages one.
#[test]
fn two_messages_whose_mapping_drops_the_key_step_two_rows() {
    let program = keyed_program(
        json!([["emit", "ASK_TOUCH", { "key": "k1", "text": "x" }], ["emit", "ASK_TOUCH", { "key": "k2", "text": "x" }]]),
        json!([{ "event": "ASK_TOUCH", "triggers": "TOUCH", "source": { "kind": "any" }, "key": "@payload.key", "payloadMapping": { "text": "@payload.text" } }]),
    );
    assert_eq!(touched(&program, &["k1", "k2"]).0, 2);
}

/// Every delivery runs, an exact repeat included (EXEC-QUEUE-4).
#[test]
fn the_same_message_sent_twice_is_delivered_twice() {
    let listen = |key: Option<&str>| {
        let mut listen = json!({ "event": "ASK_TOUCH", "triggers": "TOUCH", "source": { "kind": "any" } });
        if let Some(key) = key {
            listen["key"] = json!(key);
        }
        json!([listen])
    };
    let twice = json!([["emit", "ASK_TOUCH", { "key": "k1" }], ["emit", "ASK_TOUCH", { "key": "k1" }]]);
    assert_eq!(touched(&keyed_program(twice.clone(), listen(Some("@payload.key"))), &["k1", "k1"]).0, 2);
    assert_eq!(touched(&keyed_program(twice, listen(None)), &["k1", "k1"]).0, 2);
}

/// Two listens of one input are the host's to apply: one message, a delivery by each.
#[test]
fn one_message_two_listens_of_one_input_hear_is_one_leg_and_two_deliveries() {
    let program = keyed_program(
        json!([["emit", "ASK_TOUCH", { "key": "k1", "other": "k2" }]]),
        json!([
            { "event": "ASK_TOUCH", "triggers": "TOUCH", "source": { "kind": "any" }, "key": "@payload.key" },
            { "event": "ASK_TOUCH", "triggers": "TOUCH", "source": { "kind": "any" }, "key": "@payload.other" }
        ]),
    );
    let (legs, stepped) = rows_stepped(program.clone(), program);
    assert_eq!((legs, stepped.len()), (1, 2));
}

/// A step the server replays delivers what it emitted there: a listener the browser keeps gets no second leg.
#[test]
fn a_step_the_server_replays_hands_its_emit_to_a_kept_listener_once() {
    for key in [Some("@payload.key"), None] {
        let served = keyed_schema(true, key);
        let mut browser = serde_json::to_value(&served).unwrap();
        browser["_metadata"] = json!({ "serverListens": [{ "orbital": "Other", "listen": { "event": "ASK_TOUCH", "triggers": "HEARD", "source": { "kind": "any" } } }] });
        let (legs, stepped) = rows_stepped(from_json_value(&browser).unwrap(), served);
        assert_eq!((legs, stepped.len()), (1, 1), "per {key:?}");
    }
}

/// Only an emitter a browser runs can have its message posted: a record that names a server trait steps no keyed row.
#[test]
fn a_posted_message_that_names_a_server_trait_as_its_sender_steps_no_row_of_a_listen() {
    let browser = keyed_kernel_of(crate::support::TestKernel::client());
    let mut leg = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs.remove(0);
    let source = &mut leg.delivery.as_mut().unwrap().source;
    (source.r#trait, source.orbital) = (Some("Facade".to_string()), Some("Social".to_string()));
    let host = crate::embed::EmbeddedServer::new(keyed_schema(true, Some("@payload.key")), crate::support::SCHEDULER).unwrap();
    host.start("Social", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let _ = host.start("Social", leg);
    assert_ne!(host.kernel().program_turn().get_state("Facade", Some("k1")).map(|held| held.current_state.to_string()).as_deref(), Some("touched"));
}

/// A fold's own steps post by the same rule as a dispatch's.
#[test]
fn two_messages_a_folded_step_sends_to_one_server_listener_are_two_legs() {
    for key in [Some("@payload.key"), None] {
        let mut schema = serde_json::to_value(keyed_schema(true, key)).unwrap();
        let grid = &mut schema["orbitals"][0]["traits"][0];
        grid["listens"] = json!([{ "event": "MAP_RESULT", "triggers": "LOAD", "source": { "kind": "any" } }]);
        grid["stateMachine"]["transitions"][0]["effects"] = json!([["emit", "ASK_TOUCH", { "key": "k1" }], ["emit", "ASK_TOUCH", { "key": "k2" }]]);
        let kernel = orbital_core_runtime::embed::EmbeddedKernel::new(from_json_value(&schema).unwrap(), "c1", crate::support::SCHEDULER).unwrap();
        kernel.mount(vec!["Grid".to_string()]).unwrap();
        let answer = orbital_core_runtime::effects::response::EventResponse {
            success: true,
            transitioned: true,
            emitted_events: vec![orbital_core_base::bus_event::EmittedEvent {
                external: None,
                event: "MAP_RESULT".to_string(),
                payload: None,
                source: Some(orbital_core_base::bus_event::BusEventSource { r#trait: Some("Lister".to_string()), orbital: Some("Paths".to_string()), ..Default::default() }),
            }],
            ..Default::default()
        };
        let legs = kernel.apply_server_response(&answer, &std::collections::HashSet::new()).unwrap().server_legs;
        assert_eq!(legs.iter().filter(|r| r.leg.target_trait.as_deref() == Some("Facade")).count(), 2, "per {key:?}");
    }
}

/// The leg names no row; the host steps the one the listen's `per` names, not the trait's plain instance.
#[test]
fn a_posted_message_steps_the_row_the_hosts_listen_names() {
    let browser = keyed_kernel_of(crate::support::TestKernel::client());
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs;
    assert_eq!(legs.len(), 1);
    assert!(legs[0].entity_id.is_none() && legs[0].traits.is_none() && legs[0].entity_by_trait.is_none(), "{:?}", legs[0]);
    let host = crate::embed::EmbeddedServer::new(keyed_schema(true, Some("@payload.key")), crate::support::SCHEDULER).unwrap();
    host.start("Social", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let crate::embed::ServerProgress::Done(answer) = host.start("Social", legs[0].clone()).unwrap() else { panic!("no host ask") };
    let stepped: Vec<_> = answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").collect();
    assert_eq!(stepped.len(), 1, "{answer:?}");
    assert_eq!(host.kernel().program_turn().get_state("Facade", Some("k1")).map(|held| held.current_state.to_string()).as_deref(), Some("touched"));
    assert_ne!(host.kernel().program_turn().get_state("Facade", None).map(|held| held.current_state.to_string()).as_deref(), Some("touched"));
}

#[test]
fn control_an_unkeyed_server_listener_of_a_kept_orbital_is_posted_once() {
    assert_eq!(keyed_legs(true, None), vec![("TOUCH".to_string(), Some("Facade".to_string()))]);
}

#[test]
fn control_a_keyed_listener_of_a_left_out_orbital_is_posted_once_as_the_emitting_step() {
    assert_eq!(keyed_legs(false, Some("@payload.key")), vec![("LOAD".to_string(), Some("Grid".to_string()))]);
}

/// `Grid` also writes a browser-stored row: that work is posted to the browser's own store, which delivers no message.
fn storing_schema() -> OrbitalSchema {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    schema["orbitals"][0]["entity"] = json!({ "name": "Board", "persistence": "persistent", "collection": "boards", "browser": true, "fields": [{ "name": "id", "type": "string" }] });
    let grid = &mut schema["orbitals"][0]["traits"][0];
    grid["listens"] = json!([{ "event": "MAP_RESULT", "triggers": "LOAD", "source": { "kind": "any" } }]);
    grid["stateMachine"]["transitions"][0] = json!({ "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Board", {}], ["emit", "ASK_TOUCH", { "key": "k1" }]] });
    from_json_value(&schema).unwrap()
}

fn sent_to_facade<'l>(legs: impl Iterator<Item = &'l crate::effects::response::EventRequest>) -> usize {
    legs.filter(|leg| leg.target_trait.as_deref() == Some("Facade")).count()
}

#[test]
fn a_step_posted_only_for_browser_rows_still_sends_its_message_to_the_server() {
    let kernel = crate::support::TestKernel::client().register(storing_schema());
    let legs = kernel.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs;
    assert_eq!((legs.len(), sent_to_facade(legs.iter())), (2, 1), "{legs:?}");

    let kernel = orbital_core_runtime::embed::EmbeddedKernel::new(storing_schema(), "c1", crate::support::SCHEDULER).unwrap();
    kernel.mount(vec!["Grid".to_string()]).unwrap();
    let answer = orbital_core_runtime::effects::response::EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![orbital_core_base::bus_event::EmittedEvent {
            external: None,
            event: "MAP_RESULT".to_string(),
            payload: None,
            source: Some(orbital_core_base::bus_event::BusEventSource { r#trait: Some("Lister".to_string()), orbital: Some("Paths".to_string()), ..Default::default() }),
        }],
        ..Default::default()
    };
    let legs = kernel.apply_server_response(&answer, &std::collections::HashSet::new()).unwrap().server_legs;
    assert_eq!((legs.len(), sent_to_facade(legs.iter().map(|r| &r.leg))), (2, 1));
}

/// What a posted message says was sent is checked against its sender's own declaration, before a listen reads it.
#[test]
fn a_posted_message_whose_sent_payload_breaks_its_senders_declaration_is_refused() {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    schema["orbitals"][0]["traits"][0]["emits"][0]["payloadSchema"] = json!([{ "name": "key", "type": "string", "required": true }, { "name": "text", "type": "string" }]);
    let schema: OrbitalSchema = from_json_value(&schema).unwrap();
    let browser = crate::support::TestKernel::client().register(schema.clone());
    let leg = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs.remove(0);
    let sent = |text: serde_json::Value| {
        let host = crate::embed::EmbeddedServer::new(schema.clone(), crate::support::SCHEDULER).unwrap();
        host.start("Social", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
        let mut leg = leg.clone();
        let record = leg.delivery.as_mut().unwrap();
        (record.payload, record.payload_from_request) = (Some(from_json_value(&json!({ "key": "k1", "text": text })).unwrap()), false);
        let answered = host.start("Social", leg);
        let held = host.kernel().program_turn().get_state("Facade", Some("k1")).map(|held| held.current_state.to_string());
        (matches!(answered, Ok(crate::embed::ServerProgress::Done(answer)) if answer.success), held.as_deref() == Some("touched"))
    };
    assert_eq!(sent(json!(7)), (false, false));
    assert_eq!(sent(json!("x")), (true, true), "control: a payload the sender may send is delivered");
}

/// `Pane` moved by a step the server was never told of, then sends from a step the server replays: from where it stood.
#[test]
fn a_listeners_step_the_server_replays_starts_from_the_state_the_browser_left() {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = json!([["emit", "GO", {}]]);
    schema["orbitals"][0]["traits"][0]["emits"] = json!([{ "event": "GO", "scope": "external" }]);
    schema["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({
        "name": "Pane", "linkedEntity": "Board", "dispatch": "client",
        "listens": [{ "event": "GO", "triggers": "SEND", "source": { "kind": "any" } }],
        "stateMachine": {
            "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
            "transitions": [
                { "from": "closed", "to": "open", "event": "OPEN" },
                { "from": "open", "to": "open", "event": "SEND", "effects": [["emit", "ASK_TOUCH", { "key": "k1" }]] }
            ]
        },
        "emits": [{ "event": "ASK_TOUCH", "scope": "external" }]
    }));
    schema["orbitals"][0]["pages"][0]["traits"] = json!([{ "ref": "Grid" }, { "ref": "Pane" }]);
    let served: OrbitalSchema = from_json_value(&schema).unwrap();
    schema["_metadata"] = json!({ "serverListens": [{ "orbital": "Other", "listen": { "event": "ASK_TOUCH", "triggers": "HEARD", "source": { "kind": "any" } } }] });
    let browser = crate::support::TestKernel::client().register(from_json_value(&schema).unwrap());
    let turn = browser.program_turn();
    assert!(turn.dispatch_with_server_leg("Dash", "Pane", None, "OPEN", Value::Null, Some("c1")).unwrap().server_legs.is_empty());
    let legs = turn.dispatch_with_server_leg("Dash", "Grid", None, "LOAD", Value::Null, Some("c1")).unwrap().server_legs;
    let host = crate::embed::EmbeddedServer::new(served, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let mut stepped = 0;
    for leg in &legs {
        let crate::embed::ServerProgress::Done(answer) = host.start(if leg.target_trait.as_deref() == Some("Facade") { "Social" } else { "Dash" }, leg.clone()).unwrap() else { panic!("no host ask") };
        stepped += answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count();
    }
    assert_eq!(stepped, 1, "{legs:?}");
}

/// `Grid`'s posted step goes on into its own next one, whose message a kept listener hears: once, whoever runs that step.
fn continuing_schema(off_client: bool) -> (OrbitalSchema, OrbitalSchema) {
    let mut schema = serde_json::to_value(keyed_schema(true, Some("@payload.key"))).unwrap();
    let grid = &mut schema["orbitals"][0]["traits"][0];
    grid["listens"] = json!([{ "event": "MAP_RESULT", "triggers": "LOAD", "source": { "kind": "any" } }]);
    grid["emits"] = json!([{ "event": "ASK_TOUCH", "scope": "external" }, { "event": "LEAVE", "scope": "external" }, { "event": "NEXT" }]);
    grid["stateMachine"]["transitions"] = json!([
        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["emit", "LEAVE", {}], ["emit", "NEXT", {}]] },
        { "from": "idle", "to": "idle", "event": "NEXT", "effects": [["emit", "ASK_TOUCH", { "key": "k1" }]] }
    ]);
    let served = from_json_value(&schema).unwrap();
    if off_client {
        schema["_metadata"] = json!({ "serverListens": [{ "orbital": "Other", "listen": { "event": "LEAVE", "triggers": "HEARD", "source": { "kind": "any" } } }] });
    }
    (from_json_value(&schema).unwrap(), served)
}

#[test]
fn a_message_of_the_next_step_of_a_posted_step_is_delivered_once() {
    for off_client in [true, false] {
        let (browser, served) = continuing_schema(off_client);
        let (legs, stepped) = rows_stepped(browser, served);
        assert_eq!(stepped.len(), 1, "posted {off_client}: {legs} legs");
    }
}

#[test]
fn a_message_of_the_next_step_of_a_folded_posted_step_is_delivered_once() {
    for off_client in [true, false] {
        let (browser, served) = continuing_schema(off_client);
        let kernel = orbital_core_runtime::embed::EmbeddedKernel::new(browser, "c1", crate::support::SCHEDULER).unwrap();
        kernel.mount(vec!["Grid".to_string()]).unwrap();
        let answer = orbital_core_runtime::effects::response::EventResponse {
            success: true,
            transitioned: true,
            emitted_events: vec![orbital_core_base::bus_event::EmittedEvent {
                external: None,
                event: "MAP_RESULT".to_string(),
                payload: None,
                source: Some(orbital_core_base::bus_event::BusEventSource { r#trait: Some("Lister".to_string()), orbital: Some("Paths".to_string()), ..Default::default() }),
            }],
            ..Default::default()
        };
        let legs = kernel.apply_server_response(&answer, &std::collections::HashSet::new()).unwrap().server_legs;
        let host = crate::embed::EmbeddedServer::new(served, crate::support::SCHEDULER).unwrap();
        host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
        let mut stepped = 0;
        for leg in legs.iter().map(|r| &r.leg) {
            let crate::embed::ServerProgress::Done(answer) = host.start(if leg.target_trait.as_deref() == Some("Facade") { "Social" } else { "Dash" }, leg.clone()).unwrap() else { panic!("no host ask") };
            stepped += answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count();
        }
        assert_eq!(stepped, 1, "posted {off_client}: {} legs", legs.len());
    }
}

/// [`keyed_schema`] whose `Grid` draws a button that raises `ASK_TOUCH`.
fn pressed_schema(kept: bool, key: Option<&str>) -> OrbitalSchema {
    let mut schema = serde_json::to_value(keyed_schema(kept, key)).unwrap();
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({
        "from": "idle", "to": "idle", "event": "INIT",
        "effects": [["render-ui", "main", { "type": "button", "label": "Ask", "action": "ASK_TOUCH", "actionPayload": { "key": "k1" } }]]
    }));
    from_json_value(&schema).unwrap()
}

/// A press `Grid` only passes on (it has no arm for `ASK_TOUCH`) in a browser that keeps `Facade` or leaves its orbital
/// out: the legs posted, and how often `Facade` steps on a host that is handed them at its client door.
fn passed_on(kept: bool, key: Option<&str>) -> (usize, usize) {
    let press = orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap();
    let browser = crate::support::TestKernel::client().register(pressed_schema(kept, key));
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "ASK_TOUCH", press, Some("c1")).unwrap().server_legs;
    let host = crate::embed::EmbeddedServer::new(pressed_schema(true, key), crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let mut stepped = 0;
    for leg in &legs {
        let orbital = if leg.target_trait.as_deref() == Some("Grid") { "Dash" } else { "Social" };
        let crate::embed::ServerProgress::Done(answer) = host.start_client(orbital, leg.clone()).unwrap_or_else(|refused| panic!("{leg:?} was refused: {refused}")) else { panic!("no host ask") };
        stepped += answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count();
    }
    (legs.len(), stepped)
}

/// EXEC-DIST-8: an event reaches the listeners the host owns whether a step emitted it or a press only passed it on.
#[test]
fn a_press_passed_on_steps_a_server_listener_once_wherever_its_orbital_is() {
    for kept in [true, false] {
        for key in [None, Some("@payload.key")] {
            assert_eq!(passed_on(kept, key), (1, 1), "kept {kept}, per {key:?}");
        }
    }
}

/// A passed-on press with `edit` made to the program: what the host stepped `Facade` on, in order.
fn passed_on_edited(edit: impl Fn(&mut serde_json::Value)) -> Vec<String> {
    let program = |kept| {
        let mut schema = serde_json::to_value(pressed_schema(kept, None)).unwrap();
        edit(&mut schema);
        from_json_value::<OrbitalSchema>(&schema).unwrap()
    };
    let press = orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap();
    let browser = crate::support::TestKernel::client().register(program(true));
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "ASK_TOUCH", press, Some("c1")).unwrap().server_legs;
    let host = crate::embed::EmbeddedServer::new(program(true), crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let mut stepped = Vec::new();
    for leg in legs {
        let crate::embed::ServerProgress::Done(answer) = host.start_client("Social", leg).unwrap() else { panic!("no host ask") };
        stepped.extend(answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").filter_map(|hop| hop.event.clone()));
    }
    stepped
}

/// EXEC-QUEUE-3: a posted press is judged by the listen's `when` as any delivery is.
#[test]
fn a_passed_on_press_the_listens_guard_refuses_steps_nothing_on_the_host() {
    let guarded = |key: &'static str| passed_on_edited(move |schema| schema["orbitals"][1]["traits"][0]["listens"][0]["guard"] = json!(["=", "@payload.key", key]));
    assert_eq!(guarded("k1"), ["TOUCH"], "control: a guard that admits");
    assert_eq!(guarded("other"), Vec::<String>::new());
}

/// EXEC-QUEUE-2: the press reaches its listeners before what its arm emitted, each a delivery of its own.
#[test]
fn a_press_and_what_its_arm_emits_are_two_deliveries_in_that_order() {
    let stepped = passed_on_edited(|schema| {
        let grid = &mut schema["orbitals"][0]["traits"][0];
        grid["emits"].as_array_mut().unwrap().push(json!({ "event": "SAVED", "scope": "external" }));
        grid["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "idle", "event": "ASK_TOUCH", "effects": [["emit", "SAVED", {}]] }));
        let facade = &mut schema["orbitals"][1]["traits"][0];
        facade["listens"].as_array_mut().unwrap().push(json!({ "event": "SAVED", "triggers": "STORED", "source": { "kind": "any" } }));
        facade["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({ "from": "touched", "to": "touched", "event": "STORED" }));
    });
    assert_eq!(stepped, ["TOUCH", "STORED"]);
}

/// A `[client]` listener is judged in the browser that steps it: its posted step runs on the host whatever `when` its listen
/// states, so its server work is done.
#[test]
fn control_a_guarded_browser_listeners_posted_step_runs_on_the_host() {
    let mut schema = serde_json::to_value(pressed_schema(true, None)).unwrap();
    let facade = &mut schema["orbitals"][1]["traits"][0];
    facade["dispatch"] = json!("client");
    facade["listens"][0]["guard"] = json!(["=", "@payload.key", "k1"]);
    facade["stateMachine"]["transitions"][0]["effects"] = json!([["fetch", "SocialRun", {}]]);
    schema["orbitals"][1]["pages"] = json!([{ "name": "Social", "path": "/social", "traits": [{ "ref": "Facade" }] }]);
    let program: OrbitalSchema = from_json_value(&schema).unwrap();
    let press = orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap();
    let browser = crate::support::TestKernel::client().register(program.clone());
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "ASK_TOUCH", press, Some("c1")).unwrap().server_legs;
    assert_eq!(legs.iter().map(|leg| (leg.event.as_str(), leg.target_trait.as_deref())).collect::<Vec<_>>(), [("TOUCH", Some("Facade"))]);
    let host = crate::embed::EmbeddedServer::new(program, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let crate::embed::ServerProgress::Done(answer) = host.start_client("Social", legs[0].clone()).unwrap() else { panic!("no host ask") };
    assert_eq!(answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count(), 1, "{answer:?}");
}

/// The guard is judged on the row the press names as well.
#[test]
fn a_passed_on_press_that_names_a_row_is_judged_by_the_listens_guard() {
    let mut schema = serde_json::to_value(pressed_schema(true, None)).unwrap();
    schema["orbitals"][1]["traits"][0]["listens"][0]["guard"] = json!(["=", "@payload.key", "other"]);
    let program: OrbitalSchema = from_json_value(&schema).unwrap();
    let press = orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap();
    let browser = crate::support::TestKernel::client().register(program.clone());
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", Some("r1"), "ASK_TOUCH", press, Some("c1")).unwrap().server_legs;
    assert_eq!(legs.iter().map(|leg| leg.entity_id.as_deref()).collect::<Vec<_>>(), [Some("r1")]);
    let host = crate::embed::EmbeddedServer::new(program, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let crate::embed::ServerProgress::Done(answer) = host.start_client("Social", legs[0].clone()).unwrap() else { panic!("no host ask") };
    assert_eq!(answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count(), 0);
}

/// Two listens of one press with opposite guards: only the one that admits it steps, in whichever order they are written.
#[test]
fn a_press_two_listens_with_opposite_guards_hear_steps_the_one_that_admits_it() {
    for turned in [false, true] {
        let stepped = passed_on_edited(|schema| {
            let facade = &mut schema["orbitals"][1]["traits"][0];
            let listen = |triggers: &str, key: &str| json!({ "event": "ASK_TOUCH", "triggers": triggers, "source": { "kind": "any" }, "guard": ["=", "@payload.key", key] });
            let mut listens = vec![listen("TOUCH", "k1"), listen("REFUSE", "other")];
            if turned {
                listens.reverse();
            }
            facade["listens"] = json!(listens);
            facade["stateMachine"]["transitions"] = json!(["idle", "touched"].iter().flat_map(|from| ["TOUCH", "REFUSE"].map(|event| json!({ "from": from, "to": "touched", "event": event }))).collect::<Vec<_>>());
        });
        assert_eq!(stepped, ["TOUCH"], "turned {turned}");
    }
}

/// A press whose listen is judged on a stored row, on a host that answers every read later: the asks it made in order, and
/// how the listener stepped. `ready` is the row's own field the guard reads.
fn guarded_on_a_stored_row(ready: bool) -> (Vec<String>, Vec<String>) {
    use crate::embed::ServerProgress;
    use crate::resumable::{IoAnswer, IoReply, IoRequest};
    let mut schema = serde_json::to_value(pressed_schema(true, None)).unwrap();
    let social = &mut schema["orbitals"][1];
    social["entity"] = json!({ "name": "SocialRun", "persistence": "persistent", "read_policy": true, "update_policy": true, "fields": [
        { "name": "id", "type": "string" }, { "name": "ready", "type": "boolean" }] });
    social["auxiliaryEntities"] = json!([{ "name": "Note", "persistence": "persistent", "read_policy": true, "fields": [{ "name": "id", "type": "string" }] }]);
    social["traits"][0]["listens"][0]["guard"] = json!(["=", "@entity.ready", true]);
    social["traits"][0]["stateMachine"]["transitions"][0]["effects"] = json!([["fetch", "Note", { "id": "n1" }], ["persist", "update", "SocialRun", { "id": "r1", "ready": false }]]);
    let program: OrbitalSchema = from_json_value(&schema).unwrap();
    let press = orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap();
    let browser = crate::support::TestKernel::client().register(program.clone());
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", Some("r1"), "ASK_TOUCH", press, Some("c1")).unwrap().server_legs;
    let host = crate::embed::EmbeddedServer::new(program, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    let mut asked = Vec::new();
    let mut progress = host.start_client("Social", legs[0].clone()).unwrap();
    loop {
        let (flight, requests) = match progress {
            ServerProgress::Done(answer) => {
                let stepped = answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").map(|hop| hop.to.clone()).collect();
                return (asked, stepped);
            }
            ServerProgress::Await { flight, requests } => (flight, requests),
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        };
        let replies = requests.into_iter().map(|p| {
            let answer = match &p.request {
                IoRequest::ReadRow { entity_type, id, .. } => {
                    asked.push(format!("read {entity_type} {id}"));
                    let row = if entity_type == "SocialRun" { json!({ "id": id, "ready": ready }) } else { json!({ "id": id }) };
                    IoAnswer::Row(Ok(from_json_value(&row).unwrap()))
                }
                IoRequest::WriteRow { entity_type, id, .. } => {
                    asked.push(format!("update {entity_type} {id}"));
                    IoAnswer::Row(Ok(from_json_value(&json!({ "id": id, "ready": false })).unwrap()))
                }
                other => panic!("an unexpected ask after {asked:?}: {other:?}"),
            };
            IoReply { id: p.id, answer }
        }).collect();
        progress = host.resume(flight, replies).unwrap_or_else(|e| panic!("the resume failed after {asked:?}: {e:?}"));
    }
}

/// EXEC-STEP-7: the judgement of a posted press is a unit of its own, so a step that then waits for its host asks on its
/// replay what it asked before.
#[test]
fn a_guard_judged_on_a_stored_row_and_a_step_that_waits_replay_the_same_asks() {
    let (asked, stepped) = guarded_on_a_stored_row(true);
    assert_eq!(stepped.len(), 1, "{asked:?}");
}

#[test]
fn control_a_guard_a_stored_row_refuses_steps_nothing() {
    let (asked, stepped) = guarded_on_a_stored_row(false);
    assert!(stepped.is_empty(), "{asked:?}");
}

/// A press no step of its trait ever emits: the listener is reached only by the button (G-CROSS-959, EXEC-DIST-8).
fn only_pressed(edit: impl Fn(&mut serde_json::Value)) -> serde_json::Value {
    let mut schema = serde_json::to_value(pressed_schema(true, None)).unwrap();
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().retain(|t| t["event"] != "LOAD");
    edit(&mut schema);
    schema
}

/// What the host answers the request a browser makes of `Grid`'s button: how often `Facade` stepped, or the refusal.
fn answer_to_the_button(schema: serde_json::Value) -> Result<usize, String> {
    let program: OrbitalSchema = from_json_value(&schema).unwrap();
    let press = orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap();
    let browser = crate::support::TestKernel::client().register(program.clone());
    let legs = browser.program_turn().dispatch_with_server_leg("Dash", "Grid", None, "ASK_TOUCH", press, Some("c1")).unwrap().server_legs;
    assert_eq!(legs.len(), 1, "{legs:?}");
    sent_as(program, legs[0].clone())
}

fn sent_as(program: OrbitalSchema, request: crate::effects::response::EventRequest) -> Result<usize, String> {
    let host = crate::embed::EmbeddedServer::new(program, crate::support::SCHEDULER).unwrap();
    host.start("Dash", crate::effects::response::EventRequest { client_id: Some("c1".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
    match host.start_client("Social", request).map_err(|refused| refused.to_string())? {
        crate::embed::ServerProgress::Done(answer) if answer.success => Ok(answer.transitions.iter().flatten().filter(|hop| hop.trait_name == "Facade").count()),
        crate::embed::ServerProgress::Done(answer) => Err(format!("{:?}", answer.rejections)),
        _ => panic!("no host ask"),
    }
}

#[test]
fn a_listener_of_a_button_no_step_emits_takes_the_press_from_a_client() {
    assert_eq!(answer_to_the_button(only_pressed(|_| {})), Ok(1));
}

/// The table opens for nothing else: a listener of an event no browser part draws or emits stays the program's.
#[test]
fn control_a_listener_of_an_event_no_browser_part_raises_is_refused_to_a_client() {
    let schema = only_pressed(|schema| {
        let facade = &mut schema["orbitals"][1]["traits"][0];
        facade["listens"].as_array_mut().unwrap().push(json!({ "event": "SETTLED", "triggers": "CLOSE_BOOKS", "source": { "kind": "any" } }));
        facade["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "touched", "event": "CLOSE_BOOKS" }));
    });
    let crafted = crate::effects::response::EventRequest { event: "CLOSE_BOOKS".to_string(), target_trait: Some("Facade".to_string()), client_id: Some("c1".to_string()), ..Default::default() };
    assert!(sent_as(from_json_value(&schema).unwrap(), crafted).is_err());
}
