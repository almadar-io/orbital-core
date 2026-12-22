use super::*;

/// A server trait's frame is painted as the host sent it, whatever the client holds of the row.
#[test]
fn a_hosts_answer_is_painted_as_received() {
    let (kernel, _) = topology_kernel(editor_schema(), HostTopology::CarriesCircuitState, echo_carried);
    let old = serde_json::json!({ "id": "i1", "note": "old", "count": 1.0 });
    kernel.seed_trait("Editor", "idle", old.as_object()).unwrap();
    let note: Value = from_json_value(&serde_json::json!({ "note": "new" })).unwrap();
    kernel.dispatch("Editor", "SAVE", note).unwrap();
    let row = serde_json::to_value(kernel.snapshot_trait("Editor", None).entity).unwrap();
    assert_eq!(row["note"], serde_json::json!("new"), "the host's note is the one SAVE set: {row}");
    assert_eq!(row["count"].as_f64(), Some(4.0), "the field the host changed folds: {row}");
}

/// A fold that finds the host numbered frames past the version held posts `$FRAMES` for the frames since that version
/// under the leg's client id and folds the snapshot (EXEC-DIST-7, the web's `resyncFrames`).
#[test]
fn a_fold_past_the_version_held_resyncs_the_frames_since_it() {
    let (kernel, host) = topology_kernel(writer_schema(), HostTopology::CarriesCircuitState, gap_then_snapshot);
    kernel.dispatch("Writer", "LOAD", Value::Null).unwrap();
    let sent = host.sent.lock();
    assert_eq!(sent.iter().map(|r| r.event.as_str()).collect::<Vec<_>>(), ["LOAD", "$FRAMES"]);
    assert_eq!(sent[1].frames_since, Some(0));
    assert_eq!(sent[1].client_id.as_deref(), Some(kernel.embedded.client_id()));
    let row = serde_json::to_value(kernel.snapshot_trait("Writer", None).entity).unwrap();
    assert_eq!(row["v"], serde_json::json!("three"));
}

/// Control: an answer at the version held is folded and nothing more is posted.
#[test]
fn control_a_fold_at_the_version_held_posts_no_resync() {
    fn in_order(_: &crate::effects::response::EventRequest) -> EventResponse {
        let fields = from_json_value::<ValueMap>(&serde_json::json!({ "v": "one" })).unwrap();
        let frames = crate::effects::FrameDelta {
            session: Some("host-session".into()),
            from: 0,
            to: 1,
            ops: vec![crate::effects::FrameOp::Set { frames: vec![("Writer".into(), fields)] }],
            ..Default::default()
        };
        EventResponse { success: true, frames: Some(frames), ..Default::default() }
    }
    let (kernel, host) = topology_kernel(writer_schema(), HostTopology::CarriesCircuitState, in_order);
    kernel.dispatch("Writer", "LOAD", Value::Null).unwrap();
    assert_eq!(host.sent.lock().iter().map(|r| r.event.clone()).collect::<Vec<_>>(), ["LOAD"]);
    let row = serde_json::to_value(kernel.snapshot_trait("Writer", None).entity).unwrap();
    assert_eq!(row["v"], serde_json::json!("one"));
}

/// A mount group the host refuses has its refusal folded and the next group still goes (the web's `sendLegs` for a
/// mount): the mount reports the failure, and the browser holds no state for the refused server trait.
#[test]
fn a_refused_mount_group_is_folded_and_the_next_group_is_still_posted() {
    let (kernel, host) = topology_kernel(two_group_schema(), HostTopology::CarriesCircuitState, refuses_alpha);
    let settled = merged(kernel.mount(None, &[seed("Alpha", "INIT"), seed("Beta", "INIT")], Value::Null).unwrap().added);
    let mounted: Vec<Vec<String>> =
        host.sent.lock().iter().filter_map(|r| r.mount.as_ref()).map(|m| m.iter().map(|s| s.r#trait.clone()).collect()).collect();
    assert_eq!(mounted, [vec!["Alpha".to_string()], vec!["Beta".to_string()]]);
    assert!(!settled.success);
    assert_eq!(settled.error.as_deref(), Some("refused"));
    assert!(kernel.snapshot_trait("Alpha", None).state.is_empty(), "the browser holds no state for a server trait");
}

#[test]
fn control_a_mount_the_host_takes_posts_every_group_and_keeps_its_steps() {
    let (kernel, host) = topology_kernel(two_group_schema(), HostTopology::CarriesCircuitState, answered);
    let settled = merged(kernel.mount(None, &[seed("Alpha", "INIT"), seed("Beta", "INIT")], Value::Null).unwrap().added);
    assert_eq!(host.sent.lock().iter().filter(|r| r.mount.is_some()).count(), 2);
    assert!(settled.success);
}

#[test]
fn g_orb_676_a_self_routed_control_event_reaches_every_listener() {
    let ok = || Ok(EventResponse { success: true, ..Default::default() });
    let bridge = Arc::new(ScriptedBridge::new(vec![ok(), ok(), ok()]));
    let kernel = Client::new(self_routed_control_schema(), Some(bridge.clone() as Arc<dyn ServerBridge>)).unwrap();
    kernel.dispatch("Panel", "ADD", Value::Null).unwrap();
    let calls = bridge.calls.lock();
    let posted: Vec<(Option<String>, String)> = calls.iter().map(|c| (c.target_trait.clone(), c.event.clone())).collect();
    let reaches_picker = posted.iter().any(|(t, e)| (t.as_deref() == Some("Picker") && e == "PICK") || (t.as_deref() == Some("Panel") && e == "ADD"));
    assert!(reaches_picker, "the picker's PICK must reach the server, directly or as the seed it routes: {posted:?}");
}

#[test]
fn control_a_seed_whose_listeners_need_no_server_posts_nothing() {
    let ok = || Ok(EventResponse { success: true, ..Default::default() });
    let bridge = Arc::new(ScriptedBridge::new(vec![ok(), ok()]));
    let mut raw = serde_json::to_value(self_routed_control_schema()).unwrap();
    raw["orbitals"][0]["traits"][0]["dispatch"] = serde_json::json!("client");
    let schema: OrbitalSchema = from_json_value(&raw).unwrap();
    let kernel = Client::new(schema, Some(bridge.clone() as Arc<dyn ServerBridge>)).unwrap();
    kernel.dispatch("Panel", "HIDE", Value::Null).unwrap();
    let posted: Vec<(Option<String>, String)> = bridge.calls.lock().iter().map(|c| (c.target_trait.clone(), c.event.clone())).collect();
    assert!(posted.is_empty(), "control: an arm with no server work stays in the browser: {posted:?}");
}

/// The blocking twin of `a_ported_answer_paints_as_it_folds_and_done_carries_only_the_rest`: the same fold settles into
/// the one response.
#[test]
fn a_blocking_dispatch_settles_the_fold_the_port_paints_as_it_folds() {
    let bridge: Arc<dyn ServerBridge> = Arc::new(ScriptedBridge::new(vec![Ok(added_answer())]));
    let kernel = Client::new(books_with_tally(serde_json::json!([])), Some(bridge)).unwrap();
    kernel.dispatch("Tally", "INIT", Value::Null).unwrap();
    let response = whole(kernel.dispatch("InvoiceList", "ADD", Value::Null).unwrap());
    assert_eq!(response.states.get("Tally").map(String::as_str), Some("counting"), "{response:?}");
}

/// P-058 step 11 (Track B's ask e): a host dispatch is in view when it writes a frame a declared trait owns: the trait's
/// own frame, its `[shared]` entity's frame, or a trait instance's state.
#[test]
fn a_delta_writing_a_frame_a_declared_trait_owns_is_in_view() {
    use crate::effects::frame_delta::{FrameDelta, FrameOp};
    let kernel = Client::new(books_with_tally(serde_json::json!([])), None).unwrap();
    let writes = |op: FrameOp| kernel.embedded.kernel().delta_writes_declared_frame(&FrameDelta { ops: vec![op], ..Default::default() });
    assert!(writes(FrameOp::Put { frame: "Tally".into(), fields: ValueMap::default() }));
    assert!(writes(FrameOp::Set { frames: vec![("$shared::Count".into(), ValueMap::default())] }));
    assert!(writes(FrameOp::State { frame: "Tally\u{1e}r1".into(), state: "counting".into() }));
    assert!(!writes(FrameOp::Put { frame: "Elsewhere".into(), fields: ValueMap::default() }), "control");
    assert!(!writes(FrameOp::Set { frames: vec![("$shared::Elsewhere".into(), ValueMap::default())] }), "control");
    assert!(!writes(FrameOp::State { frame: "Elsewhere\u{1e}r1".into(), state: "x".into() }), "control");
    assert!(!writes(FrameOp::Clear), "control: a clear writes no frame");
}

#[test]
fn a_server_emit_heard_by_a_client_trait_paints_in_the_same_settle() {
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    let answer = EventResponse {
        success: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "PAINTS".to_string(),
            payload: None,
            source: Some(BusEventSource { r#trait: Some("Session".to_string()), orbital: Some("Main".to_string()), ..Default::default() }),
        }],
        ..Default::default()
    };
    let bridge = Arc::new(ScriptedBridge::new(vec![Ok(answer)]));
    let kernel = Client::new(guest_stage_schema(), Some(bridge.clone() as Arc<dyn ServerBridge>)).unwrap();
    kernel.dispatch("Stage", "INIT", Value::Null).unwrap();
    let input = kernel.begin("Session", "OPEN", Value::Null);
    let delta = merged(kernel.settle(input).unwrap().added);
    assert_eq!(bridge.calls.lock().len(), 1);
    assert_eq!(delta.states.get("Stage"), Some(&"shown".to_string()), "states: {:?}", delta.states);
    let painted = delta.client_effects_by_trait.as_ref().is_some_and(|by| by.iter().any(|t| t.trait_name == "Stage"));
    assert!(painted, "Stage's render-ui comes back in this settle: {:?}", delta.client_effects_by_trait);
}

#[test]
fn local_answer_carries_transitions_only_when_the_host_observes() {
    let silent = Client::new(one_hop_schema(), None).unwrap();
    let input = silent.begin("Mover", "GO", Value::Null);
    let local = merged(silent.local(input));
    assert!(local.transitions.is_none(), "undeclared: {:?}", local.transitions);

    let watching = Client::new(one_hop_schema(), None).unwrap();
    watching.set_observes_transitions(true);
    let input = watching.begin("Mover", "GO", Value::Null);
    let local = merged(watching.local(input));
    assert!(local.transitions.as_ref().is_some_and(|hops| !hops.is_empty()), "declared: {:?}", local.transitions);
}

#[test]
fn a_plan_equals_the_plan_of_the_unflown_wire_for_a_dispatch_with_server_legs() {
    let schema = schema_of(vec![
        orbital(
            "Alpha",
            "Note",
            vec![serde_json::json!({
                "name": "Ticker", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "FIRE", "effects": [["emit", "BEAT", {}]] }
                    ]
                }
            })],
        ),
        orbital("Beta", "Task", vec![persistor_trait()]),
    ]);
    let kernel = Client::new(schema, None).unwrap();
    kernel.dispatch("Ticker", "INIT", Value::Null).unwrap();
    let dispatch = dispatch_of(&kernel, "Ticker", "FIRE");
    assert!(!dispatch.server_legs.is_empty());
    let wire = kernel.embedded.unflown_wire("Alpha", dispatch.clone()).unwrap();
    let plan = kernel.plan(&dispatch).unwrap();
    assert_eq!(planned_json(&plan.by), planned_json(&ByTopology::of_dispatch(&wire)));
    assert!(!plan.by.carries.legs.is_empty());
}
