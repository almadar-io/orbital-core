use super::*;

/// A dispatch as the port begins it: posted, then taken once its last message ran.
fn begun(kernel: &ClientKernel, trait_name: &str, event: &str) -> BegunDispatch {
    let waiting = kernel.post_begin(trait_name, None, event, Value::Null).unwrap();
    kernel.take_begun(&waiting).expect("the dispatch landed").unwrap()
}

/// Riya (2026-09-24): a mount's seeder INIT must not reach a sibling before
/// that sibling's own INIT. `local` traits keep the dispatch client-only.
#[test]
fn remount_holds_a_seed_until_the_receivers_init() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "Boot",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Level",
            "entity": { "name": "World", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Seeder", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "SEED", {}]] }] } },
                { "name": "Body", "dispatch": "client",
                  "listens": [{ "event": "SEED", "triggers": "SET", "source": { "kind": "trait", "trait": "Seeder" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }, { "name": "seeded" }],
                    "transitions": [
                        { "from": "idle", "to": "ready", "event": "INIT" },
                        { "from": "ready", "to": "seeded", "event": "SET" }
                    ] } }
            ]
        }]
    })))
    .unwrap();
    let kernel = Client::new(schema, None).unwrap();
    kernel.embedded().remount(["Seeder", "Body"].map(String::from).to_vec()).unwrap();
    kernel
        .dispatch("Seeder", "INIT", Value::Null)
        .unwrap();
    let response = whole(kernel.dispatch("Body", "INIT", Value::Null).unwrap());
    assert_eq!(response.states.get("Body"), Some(&"seeded".to_string()));
}

#[test]
fn client_kernel_hybrid_persist_posts_one_leg_replaying_its_step() {
    let bridge = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse::success(""))]));
    let kernel = Client::new(
        hybrid_with_stray_persist_schema(),
        Some(Arc::clone(&bridge) as Arc<dyn ServerBridge>),
    )
    .unwrap();
    let response = whole(kernel
        .dispatch("LocalToggle", "CREATE", Value::Null)
        .unwrap());
    assert!(response.success);
    assert_eq!(
        response.states.get("LocalToggle"),
        Some(&"created".to_string())
    );
    let calls = bridge.calls.lock();
    assert_eq!(calls.len(), 1, "the step's own server work is posted once");
    assert_eq!(calls[0].target_trait.as_deref(), Some("LocalToggle"));
    assert_eq!(calls[0].event, "CREATE");
}

#[test]
fn control_a_hybrid_step_with_no_server_work_never_posts() {
    let bridge: Arc<dyn ServerBridge> = Arc::new(PanicBridge);
    let kernel = Client::new(hybrid_with_stray_persist_schema(), Some(bridge)).unwrap();
    let response = whole(kernel
        .dispatch("LocalToggle", "INIT", Value::Null)
        .unwrap());
    assert!(response.success);
}

/// A `local` seed whose cascade reaches a listener that needs the server posts that
/// listener's leg (orbital-core keeps it: `client_env_local_seed_posts_its_cascade_server_work`).
#[test]
fn a_local_seed_posts_the_server_work_its_cascade_reaches() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [
                { "name": "Composer", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "SUBMITTED", {}]] }
                    ] } },
                { "name": "Persistor", "linkedEntity": "Note",
                  "listens": [{ "event": "SUBMITTED", "triggers": "SAVE", "source": { "kind": "trait", "trait": "Composer" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "saved", "event": "SAVE", "effects": [["persist", "create", "Note", { "title": "x" }]] }
                    ] } }
            ]
        }]
    })))
    .unwrap();
    let server = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse::success(""))]));
    let kernel =
        Client::new(schema, Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    kernel
        .dispatch("Composer", "INIT", Value::Null)
        .unwrap();
    kernel
        .dispatch("Composer", "SUBMIT", Value::Null)
        .unwrap();
    let calls = server.calls.lock();
    assert_eq!(calls.len(), 1, "the listener's server work is posted");
    assert_eq!(calls[0].target_trait.as_deref(), Some("Persistor"));
}

#[test]
fn client_kernel_persisted_awaited_posts_leg_and_folds() {
    let mut row = ValueMap::default();
    row.insert("id".into(), Value::string("n-1"));
    row.insert("title".into(), Value::string("From server"));
    let mut data = HashMap::new();
    data.insert("Note".to_string(), vec![Value::object(row)]);

    let server_response = EventResponse {
        success: true,
        data: Some(data),
        ..Default::default()
    };
    let bridge = Arc::new(ScriptedBridge::new(vec![Ok(server_response)]));
    let kernel = Client::new(
        persisted_awaited_with_watcher_schema(),
        Some(Arc::clone(&bridge) as Arc<dyn ServerBridge>),
    )
    .unwrap();

    let settled = kernel
        .dispatch("Persistor", "CREATE", Value::Null)
        .unwrap();
    let response = merged(settled.local.clone());

    // A server trait runs nothing in the browser: its event is posted as one leg to it.
    assert!(response.success);
    assert!(
        response.data.is_none(),
        "presented response stays the local one, not the server's"
    );
    let response = whole(settled);
    assert!(
        !response.states.contains_key("Persistor"),
        "the browser holds no state for a server trait: {:?}",
        response.states
    );
    let calls = bridge.calls.lock();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target_trait.as_deref(), Some("Persistor"));
    assert_eq!(calls[0].event, "CREATE");
    drop(calls);

    // The fold landed the server's data into the entity source.
    let folded = kernel.embedded.entities().read("Note", "n-1").unwrap();
    assert_eq!(
        folded.as_object().and_then(|o| o.get("title")),
        Some(&Value::string("From server"))
    );

    assert!(
        kernel.embedded.kernel().program_turn().get_state("Watcher", None).is_none(),
        "control: a server listener is never stepped in the browser"
    );
}

#[test]
fn begin_paints_locally_and_posts_nothing_until_settle() {
    let bridge = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse {
        success: true,
        ..Default::default()
    })]));
    let kernel = Client::new(
        persisted_awaited_with_watcher_schema(),
        Some(bridge.clone() as Arc<dyn ServerBridge>),
    )
    .unwrap();
    kernel.wake(0).unwrap();
    let input = kernel.begin("Persistor", "CREATE", Value::Null);
    let local = merged(kernel.local(input));
    assert!(
        !local.states.contains_key("Persistor"),
        "a server trait paints nothing before its answer: {:?}",
        local.states
    );
    assert!(!kernel.asked().is_empty());
    assert!(
        bridge.calls.lock().is_empty(),
        "nothing posted before settle"
    );
    assert!(
        kernel.awaited(input).iter().any(|a| a.trait_name == "Persistor"),
        "the persisting trait awaits its leg: {:?}",
        kernel.awaited(input)
    );
    let delta = merged(kernel.settle(input).unwrap().added);
    assert_eq!(bridge.calls.lock().len(), 1);
    assert!(
        delta.states.is_empty(),
        "control: settle adds only what the server answered"
    );
    assert!(delta.client_effects().is_empty());
}

#[test]
fn a_later_server_flight_is_asked_for_at_once_and_settles_after_the_earlier_fold() {
    let bridge = Arc::new(ScriptedBridge::new(vec![
        Ok(EventResponse {
            success: true,
            ..Default::default()
        }),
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
    kernel.wake(0).unwrap();
    let first = kernel.begin("InvoiceList", "ADD", Value::Null);
    let second = kernel.begin("InvoiceList", "ADD", Value::Null);
    assert_eq!(kernel.asked().len(), 2, "a native host has both legs open");
    assert!(bridge.calls.lock().is_empty());
    assert!(!kernel.is_settled(second));
    kernel.settle(second).unwrap();
    assert!(kernel.is_settled(first));
    assert_eq!(bridge.calls.lock().len(), 2);
}

#[test]
fn an_unsettled_flight_holds_no_later_one_and_a_dropped_one_is_ended_once() {
    let bridge = Arc::new(ScriptedBridge::new(vec![Ok(EventResponse {
        success: true,
        ..Default::default()
    })]));
    let kernel = Client::new(
        books_schema(),
        Some(bridge.clone() as Arc<dyn ServerBridge>),
    )
    .unwrap();
    kernel.wake(0).unwrap();
    let abandoned = begun(&kernel, "InvoiceList", "ADD");
    let later = kernel.begin("InvoiceList", "ADD", Value::Null);
    let abandoned_number = abandoned.flight.as_ref().unwrap().number;
    let later_number = kernel.embedded.fold_order().newest().unwrap();
    assert_eq!(kernel.asked().len(), 1, "the later leg waits for no other flight");
    drop(abandoned);
    kernel.wake(0).unwrap();
    kernel.settle(later).unwrap();
    assert_eq!(bridge.calls.lock().len(), 1);
    assert!(!kernel.embedded.end_flight(abandoned_number), "the dropped flight is ended once");
    assert!(!kernel.embedded.end_flight(later_number), "the settled flight is ended once");
}

#[test]
fn a_dispatchs_planned_flight_and_its_place_in_the_order_are_one_number() {
    let bridge = Arc::new(ScriptedBridge::new(vec![]));
    let kernel = Client::new(books_schema(), Some(bridge as Arc<dyn ServerBridge>)).unwrap();
    let first = begun(&kernel, "InvoiceList", "ADD");
    let second = begun(&kernel, "InvoiceList", "ADD");
    let first_number = first.flight.as_ref().unwrap().number;
    let second_number = second.flight.as_ref().unwrap().number;
    assert!(first_number < second_number);
    assert!(kernel.embedded.end_flight(first_number), "the flight's number is an open flight of the embedded kernel");
    assert!(kernel.embedded.end_flight(second_number), "the flight's number is an open flight of the embedded kernel");
}

/// An emit folded for the client port ends no flight: the dispatch still out keeps the resync gate and live pushes waiting.
#[test]
fn a_peer_emit_folded_by_the_client_leaves_the_open_flight_open() {
    let bridge = Arc::new(ScriptedBridge::new(vec![]));
    let kernel = Client::new(books_schema(), Some(bridge as Arc<dyn ServerBridge>)).unwrap();
    let begun = begun(&kernel, "InvoiceList", "ADD");
    let number = begun.flight.as_ref().unwrap().number;
    let emitted = orbital_core_base::bus_event::EmittedEvent { external: None, event: "PING".into(), payload: None, source: None };
    kernel.peer_emit_job(&emitted).unwrap();
    assert!(kernel.embedded.end_flight(number), "the dispatch's flight is still open");
}

#[test]
fn a_server_traits_event_is_sent_up_and_no_state_is_created_for_it_here() {
    let ok = Ok(EventResponse { success: true, ..Default::default() });
    let bridge = Arc::new(ScriptedBridge::new(vec![ok]));
    let kernel = Client::new(frames_only_schema(), Some(bridge.clone() as Arc<dyn ServerBridge>)).unwrap();
    kernel.dispatch("Remote", "PING", Value::Null).unwrap();
    let posted: Vec<(Option<String>, String)> = bridge.calls.lock().iter().map(|c| (c.target_trait.clone(), c.event.clone())).collect();
    assert_eq!(posted, [(Some("Remote".to_string()), "PING".to_string())]);
    let held = kernel.snapshot_trait("Remote", None);
    assert!(held.state.is_empty(), "the browser holds no state for a server trait: {}", held.state);
    assert!(held.entity.is_null(), "the browser holds no row for a server trait: {:?}", held.entity);
}

#[test]
fn control_a_client_traits_event_steps_here_and_posts_nothing() {
    let kernel = Client::new(frames_only_schema(), Some(Arc::new(PanicBridge) as Arc<dyn ServerBridge>)).unwrap();
    let response = whole(kernel.dispatch("Local", "PING", Value::Null).unwrap());
    assert_eq!(response.states.get("Local"), Some(&"pinged".to_string()));
    let held = serde_json::to_value(kernel.snapshot_trait("Local", None).entity).unwrap();
    assert_eq!(held["title"], serde_json::json!("ping"), "{held}");
}

#[test]
fn a_frame_received_for_a_server_trait_is_painted_as_the_host_sent_it() {
    let kernel = Client::new(frames_only_schema(), None).unwrap();
    kernel.embedded().apply_server_response(&host_frames("Remote", "from the host"), &std::collections::HashSet::new()).unwrap();
    let held = serde_json::to_value(kernel.snapshot_trait("Remote", None).entity).unwrap();
    assert_eq!(held["title"], serde_json::json!("from the host"), "{held}");
    kernel.embedded().apply_server_response(&host_frames("Remote", "again"), &std::collections::HashSet::new()).unwrap();
    let held = serde_json::to_value(kernel.snapshot_trait("Remote", None).entity).unwrap();
    assert_eq!(held["title"], serde_json::json!("again"), "the newest frame replaces the one painted: {held}");
}
