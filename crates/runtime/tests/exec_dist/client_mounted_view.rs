// G-ORBITAL-SHELL-TYPESCRIPT-162: a push to a client carries the emits and frames of the traits its page mounts, and
// nothing of a browser-run trait its mount seeds never named.

use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::ValueMap;
use orbital_core_runtime::effects::{EventResponse, FrameDelta, FrameOp, HostDispatch, LiveBroadcastItem, LiveTarget};
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::entity_source::InMemoryEntityCache;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

fn kernel() -> Arc<RuntimeKernel> {
    let traits: Vec<serde_json::Value> = ["Shown", "Hidden"].map(|name| json!({ "name": name, "linkedEntity": "Obj", "dispatch": "client",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PING" }] } })).into();
    let schema: OrbitalSchema = from_json_value(&json!({ "name": "Mounted", "typeContractVersion": 1, "orbitals": [{
        "name": "Desk",
        "entity": { "name": "Obj", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": traits,
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }, { "ref": "Hidden" }] }] }] }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config());
    kernel.register_schema(schema).unwrap();
    kernel.mount_client("page-1", "Desk", ["Shown"]);
    kernel
}

fn emitted(emitter: &str) -> EmittedEvent {
    EmittedEvent { external: None, event: format!("{emitter}_SAID"), payload: None, source: Some(BusEventSource { r#trait: Some(emitter.to_string()), ..Default::default() }) }
}

fn response() -> EventResponse {
    EventResponse {
        success: true,
        emitted_events: vec![emitted("Shown"), emitted("Hidden")],
        frames: Some(FrameDelta {
            session: Some("page-1".to_string()),
            from: 0,
            to: 1,
            ops: vec![
                FrameOp::Put { frame: "Shown".to_string(), fields: ValueMap::default() },
                FrameOp::Put { frame: "Hidden#row".to_string(), fields: ValueMap::default() },
            ],
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn frames_of(response: &EventResponse) -> Vec<String> {
    response.frames.as_ref().unwrap().ops.iter().filter_map(|op| match op {
        FrameOp::Put { frame, .. } => Some(frame.clone()),
        _ => None,
    }).collect()
}

fn emits_of(response: &EventResponse) -> Vec<String> {
    response.emitted_events.iter().map(|e| e.event.clone()).collect()
}

#[test]
fn a_client_view_omits_the_emits_and_frames_of_a_trait_its_page_does_not_mount() {
    let kernel = kernel();
    let view = kernel.client_view_for(response(), Some("page-1")).unwrap();
    assert_eq!(emits_of(&view), ["Shown_SAID"]);
    assert_eq!(frames_of(&view), ["Shown"]);
}

#[test]
fn control_a_client_that_mounted_nothing_keeps_every_emit_and_frame() {
    let kernel = kernel();
    let view = kernel.client_view_for(response(), Some("page-2")).unwrap();
    assert_eq!(emits_of(&view), ["Shown_SAID", "Hidden_SAID"]);
    assert_eq!(frames_of(&view), ["Shown", "Hidden#row"]);
}

#[test]
fn a_push_to_a_session_omits_an_unmounted_traits_frame_and_keeps_a_mounted_one() {
    let kernel = kernel();
    let item = |emitter: &str| LiveBroadcastItem {
        event: format!("{emitter}_SAID"),
        payload: None,
        source: BusEventSource { r#trait: Some(emitter.to_string()), ..Default::default() },
        origin_client_id: None,
        target: LiveTarget::Peers,
        dispatch: Some(HostDispatch { orbital_name: "Desk".to_string(), request: EventRequest::default(), response: Box::new(response()) }),
        ran_as_ref: None,
        op: None,
    };
    assert!(kernel.live_item_for(&item("Hidden"), "page-1").is_none(), "an emit of an unmounted trait was pushed");
    let kept = kernel.live_item_for(&item("Shown"), "page-1").expect("the mounted trait's item is pushed");
    let pushed = kept.dispatch.unwrap().response;
    assert_eq!(frames_of(&pushed), ["Shown"]);
    assert_eq!(emits_of(&pushed), ["Shown_SAID"]);
}

/// Home places `Shown` (it seeds) and `Quiet` (no lifecycle arm, so no seed names it) of two orbitals; Away places `Elsewhere`.
fn paged_kernel() -> Arc<RuntimeKernel> {
    let quiet = |name: &str| json!({ "name": name, "linkedEntity": "Obj", "dispatch": "client",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PING" }] } });
    let seeded = json!({ "name": "Shown", "linkedEntity": "Obj", "dispatch": "client",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } });
    let entity = json!({ "name": "Obj", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] });
    let schema: OrbitalSchema = from_json_value(&json!({ "name": "Paged", "typeContractVersion": 1, "orbitals": [
        { "name": "Desk", "entity": entity, "traits": [seeded, quiet("Elsewhere")],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }, { "ref": "Quiet" }] },
                    { "name": "Away", "path": "/away", "traits": [{ "ref": "Elsewhere" }] }] },
        { "name": "Side", "entity": entity, "traits": [quiet("Quiet")], "pages": [] }] }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config());
    kernel.register_schema(schema).unwrap();
    kernel
}

fn said(kernel: &RuntimeKernel, client: &str) -> Vec<String> {
    let response = EventResponse { success: true, emitted_events: ["Shown", "Quiet", "Elsewhere"].map(emitted).into(), ..Default::default() };
    emits_of(&kernel.client_view_for(response, Some(client)).unwrap())
}

/// A page's trait with no lifecycle arm has no seed; the route's mount holds it all the same (EXEC-SEED-8, EXEC-TICK-6),
/// so what it says reaches the page.
#[test]
fn a_routes_mount_holds_every_trait_of_its_page_the_unseeded_ones_too() {
    let kernel = paged_kernel();
    let request: EventRequest = from_json_value(&json!({ "event": "INIT", "clientId": "page-1", "route": "/", "mount": [{ "trait": "Shown", "event": "INIT" }] })).unwrap();
    kernel.host_turn(Some("page-1")).record_request_mount("Desk", &request);
    assert_eq!(said(&kernel, "page-1"), ["Shown_SAID", "Quiet_SAID"]);
    assert!(kernel.trait_mounted("Quiet") && !kernel.trait_mounted("Elsewhere"));
    // The browser leaves a page with one `$UNMOUNT` per owning orbital.
    for (orbital, left) in [("Desk", "Shown"), ("Side", "Quiet")] {
        let leave: EventRequest = from_json_value(&json!({ "event": "$UNMOUNT", "clientId": "page-1", "unmount": [left] })).unwrap();
        kernel.release_request(orbital, &leave).expect("an unmount");
    }
    assert!(!kernel.trait_mounted("Shown") && !kernel.trait_mounted("Quiet"), "the page left whole");
}

#[test]
fn control_a_mount_naming_no_route_holds_only_its_seeds() {
    let kernel = paged_kernel();
    let request: EventRequest = from_json_value(&json!({ "event": "INIT", "clientId": "page-1", "mount": [{ "trait": "Shown", "event": "INIT" }] })).unwrap();
    kernel.host_turn(Some("page-1")).record_request_mount("Desk", &request);
    assert_eq!(said(&kernel, "page-1"), ["Shown_SAID"]);
}

/// A `[client]` View on Home whose `ASK` leaves a `call-service` to a server leg, keyed by `key` when one is given.
fn asking_schema(key: Option<&str>) -> OrbitalSchema {
    let mut options = json!({ "emit": { "success": "ANSWERED" } });
    if let Some(key) = key {
        options["key"] = json!(key);
    }
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Item", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "done" }, { "name": "stale" }],
                "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK", "effects": [["call-service", "svc", "work", {}, options]] },
                    { "from": "asking", "to": "done", "event": "ANSWERED" },
                    { "from": "idle", "to": "stale", "event": "ANSWERED" }] } },
            { "name": "Other", "linkedEntity": "Item", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] },
                  { "name": "Away", "path": "/away", "traits": [{ "ref": "Other" }] }] }] }))
    .unwrap()
}

/// What the page does between View's `ASK` and its answer.
#[derive(Clone, Copy)]
enum Between {
    Nothing,
    SamePageOpened,
    Left,
    LeftAndEntered,
}

/// View's state once its `ASK` leg is answered.
fn answered(key: Option<&str>, between: Between) -> Option<String> {
    use orbital_core_runtime::embed::EmbeddedKernel;
    let c = EmbeddedKernel::new(asking_schema(key), "c1", crate::support::SCHEDULER).unwrap();
    let held = |c: &EmbeddedKernel| c.kernel().program_turn().get_state("View", None).map(|t| t.current_state);
    let open = |route: &str| c.kernel().program_turn().record_route_page(route).unwrap();
    open("/");
    c.mount(vec!["View".to_string()]).unwrap();
    let wire = c.dispatch("View", None, "ASK", orbital_core_base::value::Value::Null).unwrap();
    assert_eq!(held(&c).as_deref(), Some("asking"));
    match between {
        Between::Nothing => {}
        Between::SamePageOpened => open("/"),
        Between::Left | Between::LeftAndEntered => {
            c.unmount(vec!["View".to_string()]).unwrap();
            open("/away");
            c.mount(vec!["Other".to_string()]).unwrap();
        }
    }
    if matches!(between, Between::LeftAndEntered) {
        c.unmount(vec!["Other".to_string()]).unwrap();
        open("/");
        c.mount(vec!["View".to_string()]).unwrap();
    }
    let response = EventResponse {
        success: true,
        emitted_events: vec![EmittedEvent { external: None, event: "ANSWERED".to_string(), payload: None,
            source: Some(BusEventSource { orbital: Some("Main".to_string()), ..BusEventSource::from_trait("View") }) }],
        ..Default::default()
    };
    let already = wire.already_delivered.iter().cloned().collect();
    c.apply_server_response_since(&response, &already, wire.flight).unwrap();
    held(&c)
}

fn not_reached(state: Option<String>) -> bool {
    !matches!(state.as_deref(), Some("done" | "stale"))
}

#[test]
fn a_keyed_answer_after_the_client_left_the_page_is_dropped() {
    assert!(not_reached(answered(Some("k"), Between::Left)));
}

#[test]
fn an_unkeyed_answer_after_the_client_left_the_page_is_dropped() {
    assert!(not_reached(answered(None, Between::Left)));
}

#[test]
fn an_answer_after_re_entry_does_not_reach_the_new_client_instance() {
    assert!(not_reached(answered(Some("k"), Between::LeftAndEntered)));
}

#[test]
fn control_an_answer_of_the_current_visit_lands() {
    assert_eq!(answered(Some("k"), Between::Nothing).as_deref(), Some("done"));
}

#[test]
fn control_the_same_page_opened_again_is_the_same_visit() {
    assert_eq!(answered(Some("k"), Between::SamePageOpened).as_deref(), Some("done"));
}

/// Home holds `View` and `Layout`, Away holds `Other` and `Layout`; `Other` and `Layout` hear View's `ANSWERED`.
fn listening_schema() -> OrbitalSchema {
    let hears = |name: &str| json!({ "name": name, "linkedEntity": "Item", "dispatch": "client",
        "listens": [{ "event": "ANSWERED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "View" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }, { "from": "idle", "to": "heard", "event": "HEARD" }] } });
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Item", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "done" }, { "name": "stale" }],
                "transitions": [
                    { "from": "idle", "to": "asking", "event": "ASK", "effects": [["call-service", "svc", "work", {}, { "emit": { "success": "ANSWERED" } }]] },
                    { "from": "asking", "to": "done", "event": "ANSWERED" },
                    { "from": "idle", "to": "stale", "event": "ANSWERED" }] } },
            hears("Other"), hears("Layout")],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }, { "ref": "Layout" }] },
                  { "name": "Away", "path": "/away", "traits": [{ "ref": "Other" }, { "ref": "Layout" }] }] }] }))
    .unwrap()
}

/// What the client does with the page between View's `ASK` and its answer.
#[derive(Clone, Copy)]
enum Navigation {
    Entered,
    LeftThenEntered,
    LeftThenSamePageEntered,
}

/// The states of View, Layout and Other once View's `ASK` leg is answered.
fn answered_after(navigation: Navigation) -> [Option<String>; 3] {
    use orbital_core_runtime::embed::EmbeddedKernel;
    let c = EmbeddedKernel::new(listening_schema(), "c1", crate::support::SCHEDULER).unwrap();
    let enter = |route: &str, key: &str, traits: &[&str]| {
        c.enter(Some(route), key, traits.iter().map(|t| t.to_string()).collect()).unwrap();
        for name in traits.iter().filter(|name| **name != "View") {
            c.dispatch(name, None, "INIT", orbital_core_base::value::Value::Null).unwrap();
        }
    };
    let home = || enter("/", "home", &["View", "Layout"]);
    let away = || enter("/away", "away", &["Other", "Layout"]);
    home();
    let wire = c.dispatch("View", None, "ASK", orbital_core_base::value::Value::Null).unwrap();
    match navigation {
        Navigation::Entered => away(),
        Navigation::LeftThenEntered => {
            c.leave();
            away();
        }
        Navigation::LeftThenSamePageEntered => {
            c.leave();
            home();
        }
    }
    let response = EventResponse {
        success: true,
        emitted_events: vec![EmittedEvent { external: None, event: "ANSWERED".to_string(), payload: None,
            source: Some(BusEventSource { orbital: Some("Main".to_string()), ..BusEventSource::from_trait("View") }) }],
        ..Default::default()
    };
    let already = wire.already_delivered.iter().cloned().collect();
    c.apply_server_response_since(&response, &already, wire.flight).unwrap();
    ["View", "Layout", "Other"].map(|name| c.kernel().program_turn().get_state(name, None).map(|t| t.current_state))
}

fn assert_answer_reaches_nothing([view, layout, other]: [Option<String>; 3]) {
    assert!(not_reached(view));
    assert_ne!(layout.as_deref(), Some("heard"));
    assert_ne!(other.as_deref(), Some("heard"));
}

#[test]
fn an_answer_for_a_trait_the_entered_page_does_not_hold_reaches_nothing() {
    assert_answer_reaches_nothing(answered_after(Navigation::Entered));
}

#[test]
fn an_answer_for_a_trait_left_before_another_page_was_entered_reaches_nothing() {
    assert_answer_reaches_nothing(answered_after(Navigation::LeftThenEntered));
}

#[test]
fn control_an_answer_after_leave_and_the_same_page_entered_again_lands() {
    let [view, layout, _] = answered_after(Navigation::LeftThenSamePageEntered);
    assert_eq!(view.as_deref(), Some("done"));
    assert_eq!(layout.as_deref(), Some("heard"));
}

// EXEC-SEED-8: a page re-entered right after it was left, with no page between, is the same mount continuing.
#[test]
fn a_page_entered_right_after_it_was_left_keeps_its_state() {
    use orbital_core_runtime::embed::EmbeddedKernel;
    let c = EmbeddedKernel::new(asking_schema(None), "c1", crate::support::SCHEDULER).unwrap();
    let held = |c: &EmbeddedKernel| c.kernel().program_turn().get_state("View", None).map(|t| t.current_state);
    let enter = || c.enter(Some("/"), "home", vec!["View".to_string()]).unwrap();
    enter();
    c.dispatch("View", None, "ASK", orbital_core_base::value::Value::Null).unwrap();
    c.leave();
    enter();
    assert_eq!(held(&c).as_deref(), Some("asking"));
}
