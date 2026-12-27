use super::*;

#[test]
fn a_server_fetch_mount_returns_the_client_listeners_render_and_state() {
    let mut raw = serde_json::to_value(mount_schema()).unwrap();
    raw["orbitals"][0]["traits"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "name": "TodoView", "linkedEntity": "Item", "dispatch": "client",
            "listens": [{ "event": "LOADED", "triggers": "LOADED",
                "source": { "kind": "trait", "trait": "List" } }],
            "stateMachine": {
                "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                "transitions": [
                    { "from": "loading", "to": "loading", "event": "INIT", "effects": [
                        ["render-ui", "main", { "type": "typography", "content": "Loading" }]
                    ] },
                    { "from": "loading", "to": "ready", "event": "LOADED", "effects": [
                        ["render-ui", "main", { "type": "data-list", "entity": "@payload.data",
                            "fields": [{ "name": "id" }] }]
                    ] }
                ]
            }
        }));
    raw["orbitals"][0]["pages"] = serde_json::json!([
        { "name": "Home", "path": "/", "traits": [{ "ref": "List" }, { "ref": "TodoView" }] }
    ]);
    let schema: OrbitalSchema = from_json_value(&raw).unwrap();
    let server = Arc::new(RecordingServer {
        server: crate::client::bridge::KernelBridge::new(schema.clone(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        fail: false,
    });
    let kernel =
        Client::new(schema, Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    let settled = merged(
        kernel
            .mount(None, &[seed("List", "INIT"), seed("TodoView", "INIT")], Value::Null)
            .unwrap()
            .added,
    );
    assert_eq!(server.sent.lock().len(), 1);
    assert_eq!(kernel.snapshot_trait("TodoView", None).state, "ready");
    assert_eq!(settled.states.get("TodoView"), Some(&"ready".to_string()));
    assert!(
        settled
            .client_effects_by_trait
            .as_ref()
            .is_some_and(|effects| effects.iter().any(|entry| {
                entry.trait_name == "TodoView"
                    && matches!(
                        &entry.effect,
                        orbital_core_base::client_effect::ClientEffect::RenderUi { .. }
                    )
            })),
        "{settled:?}"
    );
}

#[test]
fn a_mount_with_no_server_backed_seed_posts_nothing() {
    let (kernel, server) = mount_kernel(false);
    kernel.post(ClientIn::Wake { picture: true });
    kernel.answer_all();
    let begun = kernel.begin_mount(None, &[seed("Title", "INIT")], Value::Null);
    assert!(kernel.asked().is_empty());
    kernel.settle(begun).unwrap();
    assert!(server.sent.lock().is_empty());
}

#[test]
fn a_failed_mount_leg_is_reported() {
    let (kernel, server) = mount_kernel(true);
    assert!(kernel.mount(None, &[seed("List", "INIT"), seed("Title", "INIT")], Value::Null).is_err());
    assert_eq!(server.sent.lock().len(), 1);
}

/// G-ORB-280: the leg a fold's own arm owes the host (a refetch after a persist's success) is posted, not left for the next dispatch.
#[test]
fn a_fold_that_owes_the_host_a_leg_posts_it_in_the_same_dispatch() {
    let bridge = Arc::new(ScriptedBridge::new(vec![
        Ok(added_answer()),
        Ok(EventResponse {
            success: true,
            ..Default::default()
        }),
    ]));
    let kernel = Client::new(
        books_schema(),
        Some(bridge.clone() as Arc<dyn ServerBridge>),
    )
    .unwrap();
    kernel
        .dispatch("InvoiceList", "ADD", Value::Null)
        .unwrap();
    let calls = bridge.calls.lock();
    assert_eq!(
        calls.iter().map(|c| c.event.as_str()).collect::<Vec<_>>(),
        ["ADD", "ADDED"]
    );
}

#[test]
fn control_a_fold_that_owes_nothing_posts_one_leg() {
    let bridge = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse {
        success: true,
        ..Default::default()
    })]));
    let kernel = Client::new(
        books_schema(),
        Some(bridge.clone() as Arc<dyn ServerBridge>),
    )
    .unwrap();
    kernel
        .dispatch("InvoiceList", "ADD", Value::Null)
        .unwrap();
    assert_eq!(bridge.calls.lock().len(), 1);
}

/// The server's own render of a trait and its emits reach the settled response (the host paints them): the browser
/// ran no step of a server trait, so none of its emits is an echo of one the client delivered.
#[test]
fn a_settled_answer_carries_the_servers_own_renders_and_undelivered_emits() {
    let render = crate::effects::response::ClientEffectByTrait {
        trait_name: "Persistor".to_string(),
        effect: from_json_value(&(serde_json::json!(["render-ui", "main", { "type": "typography", "content": "From server" }]))).unwrap(),
        event: None,
        from_state: None,
        callsite_payload: None,
        repaint: None,
    };
    let server_response = EventResponse {
        success: true,
        client_effects_by_trait: Some(vec![render]),
        emitted_events: vec![
            EmittedEvent { external: None, event: "CREATED".to_string(), payload: None, source: Some(BusEventSource::from_trait("Persistor")) },
            EmittedEvent { external: None, event: "SERVER_ONLY".to_string(), payload: None, source: Some(BusEventSource::from_trait("Persistor")) },
        ],
        ..Default::default()
    };
    let bridge: Arc<dyn ServerBridge> = Arc::new(ScriptedBridge::new(vec![Ok(server_response)]));
    let kernel = Client::new(persisted_awaited_with_watcher_schema(), Some(bridge)).unwrap();
    let response = whole(kernel.dispatch("Persistor", "CREATE", Value::Null).unwrap());
    let rendered: Vec<String> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter(|e| e.trait_name == "Persistor")
        .filter_map(|e| e.effect.render_ui_value())
        .filter_map(|v| v.as_object().and_then(|o| o.get("content")).and_then(|c| c.as_str()).map(str::to_string))
        .collect();
    assert!(rendered.contains(&"From server".to_string()), "{rendered:?}");
    let emitted: Vec<&str> = response.emitted_events.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(emitted.iter().filter(|e| **e == "SERVER_ONLY").count(), 1, "{emitted:?}");
    assert_eq!(emitted.iter().filter(|e| **e == "CREATED").count(), 1, "control: the browser delivered no CREATED, so it is carried: {emitted:?}");
}

/// EXEC-DIST-10 + EXEC-ENDPOINT-3a: the host's replay of `Link` never runs `Home`, so the `Data` hop the client
/// computed is posted after the mount leg (JS twin: `settleMount`'s `mount.hops`).
#[test]
fn a_settled_mount_posts_the_hop_a_browser_run_trait_delivered_after_its_mount_leg() {
    let (kernel, bridge) = browser_chain_kernel(false);
    kernel.mount(None, &[seed("Home", "INIT"), seed("Data", "INIT"), seed("Link", "INIT")], Value::Null).unwrap();
    let posts = bridge.posts.lock().clone();
    assert_eq!(posts.last(), Some(&("Links".to_string(), "LOAD".to_string())), "{posts:?}");
    assert_eq!(posts.iter().filter(|(_, e)| e == "LOAD").count(), 1, "{posts:?}");
}

/// P-071: the host never runs `Link`, so its emit straight to `Data` leaves as a hop too, once.
#[test]
fn control_a_settled_mount_whose_seed_emits_straight_to_the_server_trait_posts_the_hop_once() {
    let (kernel, bridge) = browser_chain_kernel(true);
    kernel.mount(None, &[seed("Home", "INIT"), seed("Data", "INIT"), seed("Link", "INIT")], Value::Null).unwrap();
    let posts = bridge.posts.lock().clone();
    assert_eq!(posts, vec![("Links".to_string(), "INIT".to_string()), ("Links".to_string(), "LOAD".to_string())]);
}

#[test]
fn g_orbital_core_146_a_native_client_mount_announces_to_its_client_listeners_and_posts_their_work_first() {
    let server = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse::success("")), Ok(EventResponse::success(""))]));
    let port = ClientPort::new(mount_announce_schema(), "test-client", crate::support::SCHEDULER).unwrap();
    port.kernel().embedded().remount(["Nav", "Data"].map(String::from).to_vec()).unwrap();
    port.post(ClientIn::Mount { route: Some("/docs/7".into()), crumb: Some("Seven".into()), seeds: mount_seeds(), payload: Some(Value::Null) });
    let outs = host_on(&port, server.as_ref());
    let painted = outs.iter().find_map(|out| if let ClientOut::Mounted { seeds, .. } = out { Some(seeds) } else { None }).expect("the mount paints");
    let first = &painted[0];
    assert_eq!((first.trait_name.as_str(), first.response.states.get("Nav").map(String::as_str)), ("Nav", Some("seen")), "the announce paints first");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { .. })), "{outs:?}");
    let calls = server.calls.lock();
    let posted: Vec<(Option<&str>, &str, Option<&str>)> =
        calls.iter().map(|c| (c.target_trait.as_deref(), c.event.as_str(), c.route.as_deref())).collect();
    assert_eq!(posted.first().copied(), Some((Some("Data"), "LOAD", None)), "the announce's server work leaves before the mount");
    assert_eq!(posted.get(1).map(|p| p.2), Some(Some("/docs/7")), "the mount leg still names the route for the host's listeners");
}

#[test]
fn control_a_native_client_mount_naming_no_route_announces_nothing() {
    let server = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse::success(""))]));
    let port = ClientPort::new(mount_announce_schema(), "test-client", crate::support::SCHEDULER).unwrap();
    port.kernel().embedded().remount(["Nav", "Data"].map(String::from).to_vec()).unwrap();
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: mount_seeds(), payload: Some(Value::Null) });
    let outs = host_on(&port, server.as_ref());
    let painted = outs.iter().find_map(|out| if let ClientOut::Mounted { seeds, .. } = out { Some(seeds) } else { None }).expect("the mount paints");
    assert_eq!(painted.iter().map(|seed| seed.trait_name.as_str()).collect::<Vec<_>>(), ["Nav", "Data"], "only the seeds paint");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { .. })), "{outs:?}");
    assert!(server.calls.lock().iter().all(|c| c.event != "LOAD"), "no $MOUNT ran, so nothing asked Data to load");
}

#[test]
fn g_orbital_shell_rust_068_a_client_seeds_emit_to_a_server_trait_is_answered_at_mount() {
    let (kernel, server, schema) = library_kernel(true);
    kernel.embedded().remount(["Library", "LibraryRows"].map(String::from).to_vec()).unwrap();
    kernel.mount(Some("/"), &library_seeds(), Value::Null).unwrap();
    let web = crate::embed::EmbeddedKernel::new(schema, kernel.embedded.client_id(), crate::support::SCHEDULER).unwrap();
    web.remount(vec!["Library".into(), "LibraryRows".into()]).unwrap();
    let planned = web.dispatch_route_mount(Some("/"), &library_seeds(), None, Value::Null).unwrap();
    let posted: Vec<Option<Vec<crate::effects::response::MountSeed>>> = server.sent.lock().iter().map(|r| r.mount.clone()).collect();
    let web_posted: Vec<Option<Vec<crate::effects::response::MountSeed>>> =
        planned.legs.iter().map(|l| l.leg.mount.clone()).chain(planned.hops.iter().map(|h| h.leg.mount.clone())).collect();
    assert_eq!(posted, web_posted, "the native client posts the mount the web plans");
    assert_eq!(kernel.snapshot_trait("Library", None).state, "ready", "{:?}", server.sent.lock());
}

#[test]
fn control_a_client_seed_that_emits_nothing_leaves_its_page_waiting() {
    let (kernel, server, _) = library_kernel(false);
    kernel.embedded().remount(["Library", "LibraryRows"].map(String::from).to_vec()).unwrap();
    kernel.mount(Some("/"), &library_seeds(), Value::Null).unwrap();
    assert_eq!(kernel.snapshot_trait("Library", None).state, "waiting");
    assert!(server.sent.lock().iter().all(|r| r.mount.as_ref().is_none_or(|m| m.iter().all(|s| s.r#trait != "Library"))));
}
