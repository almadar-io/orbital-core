use super::*;

/// G-ORBITAL-SHELL-RUST-070: a leg the host refuses because the client's session ended is posted again after a mount
/// that carries the seeds this client mounted there (the web's `sendReseeding`), so the dispatch still lands.
#[test]
fn a_leg_refused_for_an_ended_session_mounts_again_and_is_resent() {
    let (kernel, server) = ending_kernel(Some(1));
    let settled = whole(kernel.dispatch("Stats", "LOAD", Value::Null).expect("the dispatch lands after the session is revived"));
    assert!(settled.success, "{settled:?}");
    assert_eq!(posted(&server), ["mount List,Stats", "LOAD", "mount List,Stats", "LOAD"]);
}

#[test]
fn control_a_live_session_posts_the_leg_once() {
    let (kernel, server) = ending_kernel(None);
    kernel.dispatch("Stats", "LOAD", Value::Null).unwrap();
    assert_eq!(posted(&server), ["mount List,Stats", "LOAD"]);
}

/// G-CROSS-706: a client holding nothing to mount whose first leg the host refuses sets its session up with an empty
/// `$MOUNT` and posts the leg once more.
#[test]
fn g_cross_706_a_client_with_nothing_mounted_sets_its_session_up_and_resends_the_refused_leg() {
    let (kernel, server) = admitting_kernel(false);
    let settled = whole(kernel.dispatch("Saver", "SAVE", Value::Null).expect("the leg lands once the session is set up"));
    assert!(settled.success, "{settled:?}");
    assert_eq!(admitted_posts(&server), ["SAVE", "$MOUNT mount [] -", "SAVE"]);
}

/// The empty mount names the route the client last opened, so the host announces the page it is on.
#[test]
fn g_cross_706_the_empty_mount_names_the_route_the_client_last_opened() {
    let (kernel, server) = admitting_kernel(false);
    kernel.mount(Some("/"), &[], Value::Null).unwrap();
    kernel.dispatch("Saver", "SAVE", Value::Null).expect("the leg lands once the session is set up");
    let posts = admitted_posts(&server);
    assert_eq!(posts[posts.len() - 3..], ["SAVE", "$MOUNT mount [] /", "SAVE"]);
}

/// G-CROSS-1206: an empty route names no page (a guest whose viewer may open none), so opening it posts no route-only
/// leg: the host would read a leg with no event and no route as no request.
#[test]
fn an_empty_route_opens_no_route_and_posts_no_route_only_leg() {
    let (kernel, server) = admitting_kernel(false);
    kernel.mount(Some(""), &[], Value::Null).unwrap();
    let posts = admitted_posts(&server);
    assert!(posts.iter().all(|p| !p.ends_with(" mount [] ")), "no leg names an empty route: {posts:?}");
    kernel.dispatch("Saver", "SAVE", Value::Null).expect("the leg lands once the session is set up");
    let posts = admitted_posts(&server);
    assert_eq!(posts[posts.len() - 3..], ["SAVE", "$MOUNT mount [] -", "SAVE"], "the session's empty mount names no route");
}

/// A second refusal is the caller's: the leg is posted twice, never in a loop.
#[test]
fn g_cross_706_a_second_refusal_surfaces_after_one_retry() {
    let (kernel, server) = admitting_kernel(true);
    let refused = kernel.dispatch("Saver", "SAVE", Value::Null).expect_err("a host that refuses again is answered as is");
    assert_eq!(refused.message, BridgeError::SessionEnded("session never set up: mount first".into()).to_string(), "{refused:?}");
    assert_eq!(refused.cause, None, "{refused:?}");
    assert_eq!(admitted_posts(&server), ["SAVE", "$MOUNT mount [] -", "SAVE"]);
}

/// Control: a client that mounted seeds there mounts them again, not an empty mount.
#[test]
fn g_cross_706_control_a_client_holding_seeds_mounts_them_again() {
    let (kernel, server) = admitting_kernel(false);
    kernel.mount(None, &[seed("Saver", "INIT")], Value::Null).unwrap();
    *server.set_up.lock() = false;
    server.sent.lock().clear();
    kernel.dispatch("Saver", "SAVE", Value::Null).expect("the leg lands after the remount");
    assert_eq!(admitted_posts(&server), ["SAVE", "INIT mount [Saver] -", "SAVE"]);
}

/// The host's `dispatch` frame of the live stream, as it reaches the client.
fn push_frame(kernel: &Client, pushed: &crate::client::http::PushedDispatch) {
    let frame = serde_json::json!({
        "type": "dispatch",
        "orbitalName": pushed.orbital_name,
        "request": serde_json::to_value(&pushed.request).unwrap(),
        "response": serde_json::to_value(&pushed.response).unwrap(),
    });
    kernel.frame(&frame).unwrap();
}

#[test]
fn g_orbital_shell_rust_071_a_pushed_part_reaches_the_client_listener_which_asks_for_the_next() {
    let (kernel, server) = vault_chain_kernel();
    let before = loads_posted(&server).len();
    push_frame(&kernel, &pushed_part(0.0));
    assert_eq!(loads_posted(&server).len(), before + 1, "the next LOAD is posted: {:?}", server.sent.lock());
    push_frame(&kernel, &pushed_part(1.0));
    push_frame(&kernel, &pushed_part(2.0));
    assert_eq!(kernel.snapshot_trait("Reader", None).state, "loaded");
}

#[test]
fn control_a_pushed_dispatch_nobody_here_listens_to_posts_nothing() {
    let (kernel, server) = vault_chain_kernel();
    let before = server.sent.lock().len();
    let mut pushed = pushed_part(0.0);
    pushed.response.emitted_events[0].event = "UNHEARD".into();
    push_frame(&kernel, &pushed);
    assert_eq!(server.sent.lock().len(), before);
    assert_eq!(kernel.snapshot_trait("Reader", None).state, "loading");
}

/// A host that holds the circuit state is posted the event of a server-backed dispatch that delegated nothing, so its
/// copy moves (EXEC-DIST-11, the web's `planDispatch`).
#[test]
fn a_host_that_holds_the_circuit_state_is_posted_the_stateful_leg_of_a_dispatch_that_delegated_nothing() {
    let (kernel, host) = topology_kernel(shop_schema(), HostTopology::HoldsCircuitState, answered);
    // The host's first run asks the register; answered first, the dispatch's legs are asked at once.
    kernel.begin_wake(0);
    kernel.answer_all();
    let input = kernel.begin("Lister", "OPEN", Value::Null);
    assert!(!kernel.asked().is_empty());
    assert_eq!(kernel.awaited(input).iter().map(|a| a.trait_name.as_str()).collect::<Vec<_>>(), ["Lister"]);
    kernel.settle(input).unwrap();
    assert_eq!(posted_events(&host), [("OPEN".to_string(), Some("Lister".to_string()))]);
}

/// The client learns the topology from the host's answer to its program, once, and posts the legs that answer selects
/// (G-CROSS-923): no builder names it.
#[test]
fn a_client_posts_the_stateful_leg_once_the_host_it_registered_with_declares_it_holds_the_circuit_state() {
    let (kernel, host) = topology_kernel(shop_schema(), HostTopology::HoldsCircuitState, answered);
    assert!(host.registered.lock().is_empty(), "nothing is asked before the first leg is planned");
    kernel.dispatch("Lister", "OPEN", Value::Null).unwrap();
    kernel.dispatch("Lister", "LOAD", Value::Null).unwrap();
    assert_eq!(*host.registered.lock(), ["shop"], "asked once");
    assert_eq!(posted_events(&host), [("OPEN".to_string(), Some("Lister".to_string())), ("LOAD".to_string(), Some("Lister".to_string()))]);
}

/// Control: a host that carries the circuit state is posted nothing for it, as before, and a client-only dispatch posts
/// nothing on either topology.
#[test]
fn control_a_host_that_carries_the_circuit_state_is_posted_the_same_seed_leg_and_a_client_dispatch_posts_nothing() {
    let (kernel, host) = topology_kernel(shop_schema(), HostTopology::CarriesCircuitState, answered);
    kernel.begin_wake(0);
    kernel.answer_all();
    let input = kernel.begin("Lister", "OPEN", Value::Null);
    assert!(!kernel.asked().is_empty());
    kernel.settle(input).unwrap();
    assert_eq!(posted_events(&host), [("OPEN".to_string(), Some("Lister".to_string()))]);
    kernel.dispatch("Badge", "FLIP", Value::Null).unwrap();
    assert_eq!(host.sent.lock().len(), 1, "control: the client-only dispatch posts nothing");
    let (kernel, host) = topology_kernel(shop_schema(), HostTopology::HoldsCircuitState, answered);
    kernel.dispatch("Badge", "FLIP", Value::Null).unwrap();
    assert!(host.sent.lock().is_empty());
}
