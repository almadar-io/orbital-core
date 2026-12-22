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
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), Default::default());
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
    };
    assert!(kernel.live_item_for(&item("Hidden"), "page-1").is_none(), "an emit of an unmounted trait was pushed");
    let kept = kernel.live_item_for(&item("Shown"), "page-1").expect("the mounted trait's item is pushed");
    let pushed = kept.dispatch.unwrap().response;
    assert_eq!(frames_of(&pushed), ["Shown"]);
    assert_eq!(emits_of(&pushed), ["Shown_SAID"]);
}
