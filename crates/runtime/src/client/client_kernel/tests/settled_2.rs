use super::*;

#[test]
fn control_a_frame_received_for_a_client_trait_keeps_the_clients_value() {
    let kernel = Client::new(frames_only_schema(), None).unwrap();
    kernel.dispatch("Local", "PING", Value::Null).unwrap();
    kernel.embedded().apply_server_response(&host_frames("Local", "from the host"), &std::collections::HashSet::new()).unwrap();
    let held = serde_json::to_value(kernel.snapshot_trait("Local", None).entity).unwrap();
    assert_eq!(held["title"], serde_json::json!("ping"), "a `[client]` trait's frame is the client's: {held}");
}

#[test]
fn client_kernel_offline_returns_local_response() {
    let kernel = Client::new(persisted_awaited_with_watcher_schema(), None).unwrap();
    let response = whole(kernel.dispatch("Persistor", "CREATE", Value::Null).unwrap());
    assert!(response.success);
    assert!(
        !response.states.contains_key("Persistor"),
        "offline, a server trait has no answer to paint: {:?}",
        response.states
    );
    // Offline: nothing was ever posted, so the server-assigned row never lands.
    assert!(kernel.embedded.entities().read("Note", "n-1").is_err());
}

#[test]
fn a_tick_emit_fans_out_to_its_listener() {
    let kernel = fan_out_kernel(BEAT_TICK);
    kernel.wake(0).unwrap();
    let response = whole(kernel.wake(1000).unwrap());
    assert_eq!(
        response.states.get("Listener").map(String::as_str),
        Some("heard")
    );
    assert_eq!(
        kernel
            .embedded
            .kernel()
            .program_turn().get_state("Listener", None)
            .unwrap()
            .current_state,
        "heard"
    );
    assert!(
        response.emitted_events.is_empty(),
        "the cascade already delivered the emit; the caller's queue must not replay it"
    );
}

#[test]
fn control_a_tick_without_an_emit_leaves_the_listener_idle() {
    let kernel = fan_out_kernel(QUIET_TICK);
    kernel.wake(0).unwrap();
    let response = whole(kernel.wake(1000).unwrap());
    assert!(response.transitioned);
    assert!(!response.states.contains_key("Listener"));
    assert!(kernel
        .embedded
        .kernel()
        .program_turn().get_state("Listener", None)
        .is_none_or(|s| s.current_state == "idle"));
}

#[test]
fn a_cross_orbital_tick_leg_posts_to_the_owning_orbital() {
    let bridge = Arc::new(RecordingBridge::new());
    let kernel = two_orbital_kernel(false, Arc::clone(&bridge));
    kernel.wake(0).unwrap();
    kernel.wake(1000).unwrap();
    assert_eq!(
        *bridge.posts.lock(),
        vec![("Beta".to_string(), "DO_CREATE".to_string())]
    );
}

#[test]
fn a_frame_exposes_local_tick_results_before_posting_its_server_leg() {
    let bridge = Arc::new(RecordingBridge::new());
    let kernel = two_orbital_kernel(false, Arc::clone(&bridge));
    let armed = kernel.wake(0).unwrap();
    assert!(armed.local.is_empty() && armed.added.is_empty(), "the first interval pass arms the clock");
    let beat = kernel.begin_wake(1000);
    assert!(!kernel.asked().is_empty());
    assert!(!kernel.local(beat).is_empty(), "the beat is due");
    assert!(
        bridge.posts.lock().is_empty(),
        "local tick paint must precede the post"
    );
    kernel.settle(beat).unwrap();
    assert_eq!(
        *bridge.posts.lock(),
        vec![("Beta".to_string(), "DO_CREATE".to_string())]
    );
}

#[test]
fn control_a_same_orbital_tick_leg_posts_to_that_orbital() {
    let bridge = Arc::new(RecordingBridge::new());
    let kernel = two_orbital_kernel(true, Arc::clone(&bridge));
    kernel.wake(0).unwrap();
    kernel.wake(1000).unwrap();
    assert_eq!(
        *bridge.posts.lock(),
        vec![("Alpha".to_string(), "DO_CREATE".to_string())]
    );
}

#[test]
fn a_cross_orbital_dispatch_leg_posts_to_the_owning_orbital() {
    let bridge = Arc::new(RecordingBridge::new());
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
    let kernel =
        Client::new(schema, Some(Arc::clone(&bridge) as Arc<dyn ServerBridge>)).unwrap();
    kernel
        .dispatch("Ticker", "INIT", Value::Null)
        .unwrap();
    kernel
        .dispatch("Ticker", "FIRE", Value::Null)
        .unwrap();
    assert_eq!(
        *bridge.posts.lock(),
        vec![("Beta".to_string(), "DO_CREATE".to_string())]
    );
}

#[test]
fn a_tick_applies_to_another_state_does_not_fire() {
    let kernel = applies_to_kernel(serde_json::json!(["active"]));
    kernel.wake(0).unwrap();
    let response = whole(kernel.wake(1000).unwrap());
    assert!(!response.transitioned);
    assert!(
        !response.states.contains_key("Listener"),
        "no emit, no fan-out"
    );
}

#[test]
fn control_a_tick_applies_to_the_current_state_fires() {
    let kernel = applies_to_kernel(serde_json::json!(["active"]));
    kernel.dispatch("Ticker", "GO", Value::Null).unwrap();
    kernel.wake(0).unwrap();
    let response = whole(kernel.wake(1000).unwrap());
    assert!(response.transitioned);
    assert_eq!(
        response.states.get("Listener").map(String::as_str),
        Some("heard")
    );
}

#[test]
fn control_an_absent_or_empty_applies_to_means_every_state() {
    for applies_to in [serde_json::Value::Null, serde_json::json!([])] {
        let kernel = applies_to_kernel(applies_to);
        kernel.wake(0).unwrap();
        let response = whole(kernel.wake(1000).unwrap());
        assert!(response.transitioned);
    }
}

#[test]
fn a_mount_paints_every_seed_then_posts_one_mount_leg_for_the_server_backed_seeds() {
    let (_, server) = mount_kernel(false);
    let port = ClientPort::new(mount_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Mount {
        route: None,
        crumb: None,
        seeds: vec![seed("List", "INIT"), seed("Stats", "LOAD"), seed("Title", "INIT")],
        payload: None,
    });
    let outs = host_on(&port, server.as_ref());
    let painted = outs.iter().position(|out| matches!(out, ClientOut::Mounted { input: of, .. } if *of == input));
    let posted = outs.iter().position(|out| matches!(out, ClientOut::Post { .. }));
    assert!(painted.is_some() && painted < posted, "nothing is posted before the paint: {outs:?}");
    let Some(ClientOut::Mounted { seeds, awaiting, .. }) = painted.map(|at| &outs[at]) else {
        panic!("{outs:?}");
    };
    assert_eq!(
        seeds.iter().map(|s| s.trait_name.as_str()).collect::<Vec<_>>(),
        ["List", "Stats", "Title"]
    );
    let mut awaiting: Vec<&str> = awaiting.iter().map(|a| a.trait_name.as_str()).collect();
    awaiting.sort();
    assert_eq!(
        awaiting,
        ["List", "Stats"],
        "control: the local-only Title awaits nothing"
    );

    let sent = server.sent.lock();
    assert_eq!(sent.len(), 1, "one mount leg, not one request per seed");
    assert_eq!(
        sent[0].mount,
        Some(vec![seed("List", "INIT"), seed("Stats", "LOAD")])
    );
    drop(sent);
    assert_eq!(
        port.kernel().snapshot_trait("List", None).state,
        "ready",
        "the folded leg delivered LOADED"
    );
}
