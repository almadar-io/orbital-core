use orbital_core_base::json_value::{from_json_str, from_json_value};
use super::*;
use crate::client::client_kernel::{ClientIn, ClientKernel};
use crate::support::client::Client;

/// A core started on the kernel's first page, settled.
fn opened(schema: OrbitalSchema) -> ClientCore {
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.start(None);
    core.run_blocking();
    core
}

fn go(core: &mut ClientCore, path: &str, params: Option<Value>) {
    core.post(ClientIn::Navigate { path: path.into(), params, crumb: None, replace: None });
    core.run_blocking();
}

fn back(core: &mut ClientCore) {
    core.post(ClientIn::NavigateBack);
    core.run_blocking();
}

/// Same shape as `orbital-core`'s own `render_ui_schema` kernel-level fixture —
/// a bare `SHOW` transition that renders `@payload.title` into `main`.
fn render_ui_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "RenderTrait",
                "stateMachine": {
                    "states": [
                        { "name": "idle", "isInitial": true },
                        { "name": "shown" }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        {
                            "from": "idle", "to": "shown", "event": "SHOW",
                            "effects": [["render-ui", "main", { "type": "page-header", "title": "@payload.title" }]]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

/// [`render_ui_schema`] with the render trait in the browser: only a `[client]` trait steps there.
fn client_render_ui_schema() -> OrbitalSchema {
    let mut raw = serde_json::to_value(render_ui_schema()).unwrap();
    raw["orbitals"][0]["traits"][0]["dispatch"] = serde_json::json!("client");
    from_json_value(&raw).unwrap()
}

/// The render circuit (`drive_blocking` → `process_response` → `ui_slots`/
/// `trait_content`) driven through `ClientKernel` — the same fixture and
/// assertions a bridge-backed `ClientCore` would need to satisfy, re-run
/// through the client port so a regression in its wiring
/// shows up here rather than only in the lower-level `client_kernel` tests.
#[test]
fn client_core_drives_render_through_client_kernel() {
    let schema = client_render_ui_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    assert!(
        core.bridge().is_none(),
        "a core built with no bridge has none"
    );

    let mut payload = ValueMap::default();
    payload.insert("title".into(), Value::string("Hello"));
    core.drive_blocking("SHOW", Some("RenderTrait"), Value::object(payload));

    assert_eq!(core.current_state, "shown");
    let main_slot = core.ui_slots.get("main").expect("main slot rendered");
    assert_eq!(main_slot.len(), 1);
    let title = main_slot[0]
        .props
        .as_object()
        .and_then(|o| o.get("title"))
        .cloned();
    assert_eq!(title, Some(Value::string("Hello")));
}

#[test]
fn split_control_paints_the_local_response_before_server_settlement() {
    let schema = client_render_ui_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    let mut payload = ValueMap::default();
    payload.insert("title".into(), Value::string("Immediate"));
    core.post_control("SHOW", Some("RenderTrait"), Value::object(payload))
        .unwrap();
    let calls = core.run();
    assert_eq!(core.current_state, "shown");
    let title = core.ui_slots["main"][0]
        .props
        .as_object()
        .and_then(|props| props.get("title"));
    assert_eq!(title, Some(&Value::string("Immediate")));
    assert!(calls.is_empty(), "a client-only control has no server leg to settle");
    core.run_blocking();
    assert_eq!(core.current_state, "shown");
}

/// Two peer traits that both own `main`, and a third embedded by the first (`@trait.Child`).
fn peer_main_schema() -> OrbitalSchema {
    let shows = |title: &str| {
        let (show, hide) = (
            format!("SHOW_{}", title.to_uppercase()),
            format!("HIDE_{}", title.to_uppercase()),
        );
        serde_json::json!([
            { "from": "idle", "to": "shown", "event": show, "effects": [["render-ui", "main", { "type": "page-header", "title": title }]] },
            { "from": "shown", "to": "shown", "event": show, "effects": [["render-ui", "main", { "type": "page-header", "title": format!("{title}2") }]] },
            { "from": "shown", "to": "idle", "event": hide, "effects": [["render-ui", "main", null]] }
        ])
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "First", "dispatch": "client", "traitEmbedIds": { "Child": "trt_child" },
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": shows("first") } },
                { "name": "Second", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": shows("second") } },
                { "name": "Child", "id": "trt_child", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": shows("child") } }
            ]
        }]
    })))
    .unwrap()
}

fn main_titles(core: &ClientCore) -> Vec<String> {
    core.ui_slots
        .get("main")
        .map(|contents| {
            contents
                .iter()
                .map(|c| match c.props.as_object().and_then(|o| o.get("title")) {
                    Some(Value::String(title)) => title.to_string(),
                    _ => String::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// G-ORB-172: every non-embedded `main` writer stacks in first-write order (web
/// `useUISlots.aggregateSlot`, the native shells), a re-render keeps its place, and a
/// null render clears only its own source.
#[test]
fn peer_main_writers_stack_in_first_write_order_and_clear_per_source() {
    let schema = peer_main_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.drive_blocking("SHOW_FIRST", Some("First"), Value::Null);
    core.drive_blocking("SHOW_SECOND", Some("Second"), Value::Null);
    assert_eq!(main_titles(&core), ["first", "second"]);
    core.drive_blocking("SHOW_FIRST", Some("First"), Value::Null);
    assert_eq!(
        main_titles(&core),
        ["first2", "second"],
        "a re-render keeps its place"
    );
    core.drive_blocking("HIDE_SECOND", Some("Second"), Value::Null);
    assert_eq!(
        main_titles(&core),
        ["first2"],
        "a null render clears only its source"
    );
    assert!(
        !core.trait_content.contains_key("Second"),
        "nor is it left for a splice"
    );
}

#[test]
fn control_an_embedded_trait_never_writes_main_but_stays_spliceable() {
    let schema = peer_main_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.init_all_traits_blocking();
    assert!(core.is_embedded("Child"), "the port's mount names the embedded traits");
    core.drive_blocking("SHOW_FIRST", Some("First"), Value::Null);
    core.drive_blocking("SHOW_CHILD", Some("Child"), Value::Null);
    assert_eq!(main_titles(&core), ["first"]);
    assert!(core.trait_content.contains_key("Child"));
}

fn await_row(
    request: &str,
    event: &str,
    from: &str,
    trait_name: &str,
    slot: &str,
) -> orbital_core_base::ir::types::AwaitRenderRow {
    from_json_value::<orbital_core_base::ir::types::AwaitRender>(&(serde_json::json!({
        "trait": trait_name, "slot": slot, "skeleton": { "shape": { "variant": "list", "rows": 3 } }
    })))
    .map(|r| orbital_core_base::ir::types::AwaitRenderRow {
        request_trait: request.into(),
        event: event.into(),
        from: Some(vec![from.into()]),
        trait_name: r.trait_name,
        slot: r.slot,
        skeleton: r.skeleton,
    })
    .unwrap()
}

fn awaiting(trait_name: &str, event: &str, from: &str) -> crate::kernel::AwaitingTrait {
    crate::kernel::AwaitingTrait {
        trait_name: trait_name.into(),
        event: event.into(),
        from: from.into(), renders: Vec::new(),
    }
}

fn skeleton_core() -> ClientCore {
    let mut core = ClientCore::new(peer_main_schema(), None, crate::support::SCHEDULER);
    core.init_all_traits_blocking();
    core.set_await_renders(vec![
        await_row("Second", "LOAD", "idle", "Second", "main"),
        await_row("Second", "LOAD", "idle", "Child", "main"),
        await_row("Second", "LOAD", "idle", "Second", "sidebar"),
        await_row("Second", "LOAD", "idle", "Second", "modal"),
    ]);
    core.set_awaiting_motion(Some(std::time::Duration::from_millis(300)));
    core
}

#[test]
fn a_predicted_skeleton_shows_after_the_busy_delay_and_clears_when_the_dispatch_settles() {
    let mut core = skeleton_core();
    let t0 = web_time::Instant::now();
    let token = core
        .begin_awaiting(&[awaiting("Second", "LOAD", "idle")], t0)
        .expect("predicted");
    assert!(
        core.awaiting_main_contents(t0).is_empty(),
        "nothing before the busy delay"
    );
    let later = t0 + std::time::Duration::from_millis(301);
    let main = core.awaiting_main_contents(later);
    assert_eq!(
        main.len(),
        1,
        "the embedded Child is its host's frame, not a main writer"
    );
    assert_eq!(
        (main[0].pattern.as_str(), main[0].source_trait.as_deref()),
        ("skeleton", Some("Second"))
    );
    assert!(
        core.trait_content_with_awaiting(later)
            .contains_key("Child"),
        "the embedded frame gets it"
    );
    assert!(core.awaiting_slot_content("sidebar", later).is_some());
    assert!(
        core.awaiting_slot_content("modal", later).is_none(),
        "a portal slot never opens for a skeleton"
    );
    core.end_awaiting(token);
    assert!(core.awaiting_main_contents(later).is_empty());
}

#[test]
fn control_no_skeleton_when_the_theme_turns_them_off_or_nothing_is_predicted() {
    let mut core = skeleton_core();
    assert!(core
        .begin_awaiting(
            &[awaiting("Second", "SAVE", "idle")],
            web_time::Instant::now()
        )
        .is_none());
    assert!(core
        .begin_awaiting(
            &[awaiting("Second", "LOAD", "busy")],
            web_time::Instant::now()
        )
        .is_none());
    core.set_awaiting_motion(None);
    assert!(core
        .begin_awaiting(
            &[awaiting("Second", "LOAD", "idle")],
            web_time::Instant::now()
        )
        .is_none());
}

fn two_page_schema() -> OrbitalSchema {
    let shows = |title: &str| {
        serde_json::json!([
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": title }]] }
        ])
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "ListTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": shows("list") } },
                { "name": "DetailTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": shows("detail") } }
            ],
            "pages": [
                { "name": "ListPage", "path": "/notes", "traits": [{ "ref": "ListTrait" }] },
                { "name": "DetailPage", "path": "/notes/:id", "traits": [{ "ref": "DetailTrait" }] }
            ]
        }]
    })))
    .unwrap()
}

#[test]
fn a_viewer_change_opens_the_page_the_kernel_names() {
    use crate::kernel::page_circuit::HostCredential;
    let mut program = serde_json::to_value(two_page_schema()).unwrap();
    program["site"] = serde_json::json!({ "signIn": orbital_core_base::schema::types::HOST_SIGN_IN_ROUTE });
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Vault", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "DetailTrait" }] }));
    let mut core = opened(from_json_value(&program).unwrap());
    core.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    go(&mut core, "/vault", None);
    assert_eq!(core.sign_in, Some(Some("/vault".to_string())), "control: signed out, the host is asked to sign in");
    core.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    core.run_blocking();
    assert_eq!(core.current_page.as_deref(), Some("Vault"));
}

/// EXEC-CONC-8 on a native host: every leg made is handed out at once, and the host answers them in any order.
#[test]
fn a_native_host_has_several_legs_open_and_answers_them_in_any_order() {
    struct Accepts;
    impl crate::client::bridge::ServerBridge for Accepts {
        fn send_event_with_options(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
            Ok(EventResponse { success: true, ..Default::default() })
        }
        fn send_request(&self, _: &str, _: &crate::effects::response::EventRequest) -> Result<EventResponse, BridgeError> {
            Ok(EventResponse { success: true, ..Default::default() })
        }
    }
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "SaveApp", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Saver", "linkedEntity": "Item", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": [["fetch", "Item", {}]] }] } }]
        }]
    }))
    .unwrap();
    let mut core = ClientCore::new(schema, Some(Arc::new(Accepts)), crate::support::SCHEDULER);
    core.run_blocking();
    for _ in 0..3 {
        core.post_control("SAVE", Some("Saver"), Value::Null).unwrap();
    }
    let calls = core.run();
    assert_eq!(calls.iter().filter(|call| matches!(call.io, HostIo::Leg { .. })).count(), 3);
    let bridge = core.bridge().unwrap();
    for call in calls.into_iter().rev() {
        core.answer(call.call(bridge.as_ref()));
    }
    assert!(core.run().is_empty(), "nothing is left to ask");
    core.post_control("SAVE", Some("Saver"), Value::Null).unwrap();
    let next = core.run();
    let [HostCall { io: HostIo::Leg { leg, .. }, .. }] = next.as_slice() else { panic!("one leg goes") };
    assert_eq!(leg.order.as_ref().map(|place| (place.number, place.floor)), Some((4, 4)), "every earlier one is answered");
}

/// A viewer signed in on `/vault`, a gated page of a program whose sign-in is the host's own screen.
fn signed_in_at_vault() -> ClientCore {
    let mut program = serde_json::to_value(two_page_schema()).unwrap();
    program["site"] = serde_json::json!({ "signIn": orbital_core_base::schema::types::HOST_SIGN_IN_ROUTE });
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Vault", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "DetailTrait" }] }));
    let mut core = opened(from_json_value(&program).unwrap());
    core.post(ClientIn::Credential { credential: crate::kernel::page_circuit::HostCredential::Held, subject: None });
    go(&mut core, "/vault", None);
    assert_eq!(core.current_page.as_deref(), Some("Vault"));
    core
}

#[test]
fn a_finished_sign_out_starts_a_fresh_client_that_asks_the_host_to_sign_in_again() {
    let mut core = signed_in_at_vault();
    assert!(!core.page_main_contents().is_empty(), "control: a signed-in viewer is shown the gated page");
    core.entities.insert("Note".into(), vec![Arc::new(Value::string("the last viewer's row"))]);
    let before = core.client().map(str::to_string);
    core.post(ClientIn::HostAsked { op: "auth/sign-out".into(), succeeded: true });
    core.run_blocking();
    assert_ne!(core.client().map(str::to_string), before, "the last viewer's client went on");
    assert!(core.entities.is_empty(), "the last viewer's rows stayed");
    assert!(core.page_main_contents().is_empty(), "a signed-out viewer is shown the gated page");
    assert_eq!(core.sign_in.take(), Some(Some("/vault".to_string())));
    core.post(ClientIn::Credential { credential: crate::kernel::page_circuit::HostCredential::Held, subject: None });
    core.run_blocking();
    assert!(core.current_page.as_deref() == Some("Vault") && !core.page_main_contents().is_empty(), "signing in again leads back");
}

/// What a client asked and the host had not taken is sent all the same, through every restart before the host's next run.
#[test]
fn what_two_restarted_clients_had_asked_is_still_sent() {
    let mut core = signed_in_at_vault();
    let mut asked = Vec::new();
    for _ in 0..2 {
        core.leaving.push(HostCall { client: core.client().unwrap().to_string(), io: HostIo::Leg { ask: 0, orbital: "Main".into(), leg: Box::default() } });
        asked.push(core.client().unwrap().to_string());
        core.restart(None);
    }
    let sent: Vec<String> = core.run().into_iter().filter(|call| matches!(call.io, HostIo::Leg { .. })).map(|call| call.client).collect();
    assert_eq!(sent, asked);
}

#[test]
fn an_answer_the_last_viewers_client_asked_for_reaches_nobody() {
    let mut core = signed_in_at_vault();
    let late = |core: &ClientCore| HostAnswer { client: core.client().unwrap().to_string(), answered: HostAnswered::Registered(Err(BridgeError::Network("late".into()))) };
    let answer = late(&core);
    core.post(ClientIn::HostAsked { op: "auth/sign-out".into(), succeeded: true });
    core.run_blocking();
    let posted = |core: &ClientCore| core.driver.as_ref().unwrap().post(ClientIn::Wake { picture: true });
    let before = posted(&core);
    core.answer(answer);
    assert_eq!(posted(&core), before + 1, "the late answer was posted to the next viewer's client");
    core.answer(late(&core));
    assert_eq!(posted(&core), before + 3, "control: the client's own answer is posted");
}

#[test]
fn the_page_marked_initial_opens_not_the_first() {
    let mut schema = two_page_schema();
    let pages = schema.orbitals[0].pages.as_mut().unwrap();
    if let orbital_core_base::schema::types::PageRef::Inline(def) = &mut pages[1] {
        def.is_initial = Some(true);
    }
    let core = opened(schema);
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"));
}

#[test]
fn navigating_sets_the_viewer_locale_from_the_route() {
    let mut schema = two_page_schema();
    schema.locales = Some(vec![orbital_core_base::schema::NonEmptyText::lit("en"), orbital_core_base::schema::NonEmptyText::lit("ar")]);
    schema.orbitals[0].pages.as_mut().unwrap().push(
        from_json_value(&(serde_json::json!(
            { "name": "ArPage", "path": "/ar/notes", "traits": [{ "ref": "ListTrait" }] }
        )))
        .unwrap(),
    );
    let mut core = opened(schema);
    assert_eq!(core.locale().as_deref(), Some("en"), "control: before any route, the first declared");
    go(&mut core, "/ar/notes", None);
    assert_eq!(core.locale().as_deref(), Some("ar"));
    go(&mut core, "/notes/42", None);
    assert_eq!(core.locale().as_deref(), Some("ar"), "a path naming no locale takes the viewer's locale, here the one the last route set");
}

#[test]
fn a_client_started_on_a_locale_path_paints_that_locale() {
    let mut schema = two_page_schema();
    schema.locales = Some(vec![orbital_core_base::schema::NonEmptyText::lit("en"), orbital_core_base::schema::NonEmptyText::lit("ar")]);
    schema.orbitals[0].pages.as_mut().unwrap().push(
        from_json_value(&(serde_json::json!(
            { "name": "ArPage", "path": "/ar/notes", "isInitial": true, "traits": [{ "ref": "ListTrait" }] }
        )))
        .unwrap(),
    );
    let core = opened(schema.clone());
    assert_eq!(core.page_path.as_deref(), Some("/ar/notes"));
    assert_eq!(core.locale().as_deref(), Some("ar"));

    let control_schema = {
        let mut s = schema;
        s.orbitals[0].pages.as_mut().unwrap().iter_mut().for_each(|p| {
            if let orbital_core_base::schema::types::PageRef::Inline(def) = p {
                def.is_initial = None;
            }
        });
        s
    };
    let control = opened(control_schema);
    assert_eq!(control.locale().as_deref(), Some("en"), "control: a start path naming no locale takes the first declared");
}

/// R5: a path no page matches enters the page declared `[notFound]` (the unknown path keeps the page only
/// when the app declares none, which `main_shows_the_current_pages_writers_and_navigate_switches_page` pins).
#[test]
fn an_unmatched_path_enters_the_page_declared_not_found() {
    let mut schema = two_page_schema();
    let pages = schema.orbitals[0].pages.as_mut().unwrap();
    pages.push(
        from_json_value(&(serde_json::json!(
            { "name": "MissingPage", "path": "/missing", "isNotFound": true, "traits": [{ "ref": "ListTrait" }] }
        )))
        .unwrap(),
    );
    let mut core = opened(schema);
    go(&mut core, "/nowhere", None);
    assert_eq!(core.current_page.as_deref(), Some("MissingPage"));
    assert!(core.mount_fault.is_none(), "the not-found page mounts");
    assert_eq!(core.status_message, None);
    core.post(ClientIn::Back);
    core.run_blocking();
    assert_eq!(
        core.current_page.as_deref(),
        Some("ListPage"),
        "the system back returns to where the path was left"
    );
    go(&mut core, "/notes/42", None);
    assert_eq!(
        core.current_page.as_deref(),
        Some("DetailPage"),
        "control: a matching path never reaches it"
    );
}

/// The desktop shows one page at a time, like the web and native routers: `main` holds the
/// current page's writers only, and a `navigate` effect moves to the page whose path matches.
#[test]
fn main_shows_the_current_pages_writers_and_navigate_switches_page() {
    let schema = two_page_schema();
    let mut core = opened(schema);
    core.drive_blocking("INIT", Some("ListTrait"), Value::Null);
    core.drive_blocking("INIT", Some("DetailTrait"), Value::Null);
    assert_eq!(
        core.current_page.as_deref(),
        Some("ListPage"),
        "the first page when none is initial"
    );
    let titles = |core: &ClientCore| -> Vec<String> {
        core.page_main_contents()
            .iter()
            .map(|c| match c.props.as_object().and_then(|o| o.get("title")) {
                Some(Value::String(t)) => t.to_string(),
                _ => String::new(),
            })
            .collect()
    };
    assert_eq!(titles(&core), ["list"]);
    go(&mut core, "/notes/42", None);
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"));
    assert_eq!(titles(&core), ["detail"]);
    go(&mut core, "/nowhere", None);
    assert_eq!(
        core.current_page.as_deref(),
        Some("DetailPage"),
        "control: an unknown path keeps the page"
    );
    core.show_page_of("ListTrait");
    assert_eq!(core.current_page.as_deref(), Some("ListPage"));
    core.show_page_of("NoSuchTrait");
    assert_eq!(
        core.current_page.as_deref(),
        Some("ListPage"),
        "control: an unpaged trait keeps the page"
    );
}

/// G-ORB-194: the kernel cascade is the one owner of emit delivery. A dispatched
/// event whose transition emits X reaches X's listener exactly once, and the response
/// must not queue X again for `ClientCore` to replay to the emitter.
fn emit_listener_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [
                { "name": "id", "type": "string" },
                { "name": "count", "type": "number" }
            ] },
            "traits": [
                {
                    "name": "Emitter", "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "X", {}]] }
                        ]
                    }
                },
                {
                    "name": "Listener", "dispatch": "client",
                    "listens": [{ "event": "X", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Emitter" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "HEARD",
                              "effects": [["set", "@entity.count", ["+", ["default", "@entity.count", 0], 1]]] }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

#[test]
fn dispatch_response_does_not_carry_emits_the_cascade_delivered() {
    let schema = emit_listener_schema();
    let kernel = Client::new(schema, None).unwrap();
    kernel
        .dispatch("Emitter", "INIT", Value::Null)
        .unwrap();
    kernel
        .dispatch("Listener", "INIT", Value::Null)
        .unwrap();
    let settled = kernel.dispatch("Emitter", "GO", Value::Null).unwrap();
    let emitted: Vec<_> = settled.local.iter().chain(&settled.added).flat_map(|response| &response.emitted_events).collect();
    assert!(emitted.is_empty(), "the cascade already delivered X: {emitted:?}");
}

#[test]
fn process_response_never_replays_a_delivered_emit() {
    let schema = emit_listener_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.drive_blocking("INIT", Some("Emitter"), Value::Null);
    core.drive_blocking("INIT", Some("Listener"), Value::Null);
    core.drive_blocking("GO", Some("Emitter"), Value::Null);
    assert!(
        core.pending_events.is_empty(),
        "queued replay: {:?}",
        core.pending_events
    );
    let kernel = core.kernel().unwrap();
    let listener = serde_json::to_value(kernel.snapshot_trait("Listener", None).entity).unwrap();
    let emitter = serde_json::to_value(kernel.snapshot_trait("Emitter", None).entity).unwrap();
    assert_eq!(
        listener.get("count").and_then(|v| v.as_f64()),
        Some(1.0),
        "listener ran once: {listener:?}"
    );
    assert_eq!(
        emitter.get("count").and_then(|v| v.as_f64()),
        None,
        "emitter re-seeded with X: {emitter:?}"
    );
}

#[test]
fn an_emitter_handling_its_own_emit_runs_it_once() {
    let mut schema = serde_json::to_value(emit_listener_schema()).unwrap();
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
        .as_array_mut()
        .unwrap()
        .push(
            serde_json::json!({ "from": "idle", "to": "idle", "event": "X",
            "effects": [["set", "@entity.count", ["+", ["default", "@entity.count", 0], 100]]] }),
        );
    let schema: OrbitalSchema = from_json_value(&schema).unwrap();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.drive_blocking("INIT", Some("Emitter"), Value::Null);
    core.drive_blocking("INIT", Some("Listener"), Value::Null);
    core.drive_blocking("GO", Some("Emitter"), Value::Null);
    let kernel = core.kernel().unwrap();
    let emitter = serde_json::to_value(kernel.snapshot_trait("Emitter", None).entity).unwrap();
    assert_eq!(
        emitter.get("count").and_then(|v| v.as_f64()),
        Some(100.0),
        "{emitter:?}"
    );
}

fn peer_buttons_schema() -> OrbitalSchema {
    let peer = |name: &str| {
        serde_json::json!({ "name": name, "dispatch": "client", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "clicked" }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": name, "action": "CLICK" }]] },
                { "from": "idle", "to": "clicked", "event": "CLICK" }
            ] } })
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [peer("First"), peer("Second")]
        }]
    })))
    .unwrap()
}

/// A control dispatches as the trait whose content rendered it, never as the active trait
/// (the Dioxus sink once sent every click as the active trait).
#[test]
fn a_control_dispatches_as_the_trait_that_rendered_it() {
    let schema = peer_buttons_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.init_all_traits_blocking();
    assert_eq!(core.current_trait_name, "First");
    core.dispatch_control("CLICK", Some("Second"), Value::Null);
    assert_eq!(core.kernel().unwrap().snapshot_trait("Second", None).state, "clicked");
    assert_eq!(
        core.kernel().unwrap().snapshot_trait("First", None).state,
        "idle",
        "the active trait is untouched"
    );
    core.dispatch_control("CLICK", None, Value::Null);
    assert_eq!(
        core.kernel().unwrap().snapshot_trait("First", None).state,
        "clicked",
        "control: no source → the active trait"
    );
}

fn two_orbital_schema() -> OrbitalSchema {
    let orbital = |name: &str,
                   page: &str,
                   path: &str,
                   trait_name: &str,
                   effects: serde_json::Value| {
        serde_json::json!({
            "name": name,
            "entity": { "name": format!("{name}Row"), "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": trait_name, "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": trait_name }]] },
                    { "from": "idle", "to": "idle", "event": "GO", "effects": effects }
                ] } }],
            "pages": [{ "name": page, "path": path, "traits": [{ "ref": trait_name }] }]
        })
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            orbital("Home", "HomePage", "/home", "HomeTrait", serde_json::json!([["navigate", "/settings"]])),
            orbital("Settings", "SettingsPage", "/settings", "SettingsTrait", serde_json::json!([]))
        ]
    })))
    .unwrap()
}

/// A `navigate` to another orbital's page switches orbital and mounts its traits.
#[test]
fn navigating_to_another_orbitals_page_mounts_it() {
    let schema = two_orbital_schema();
    let mut core = opened(schema);
    assert_eq!(core.current_page.as_deref(), Some("HomePage"));
    core.drive_blocking("GO", Some("HomeTrait"), Value::Null);
    assert_eq!(core.current_orbital_idx, 1);
    assert_eq!(core.current_page.as_deref(), Some("SettingsPage"));
    let main = core.slot_contents("main");
    assert_eq!(main.len(), 1, "the new orbital's INIT painted its page");
    assert_eq!(main[0].source_trait.as_deref(), Some("SettingsTrait"));
}

fn items_schema() -> OrbitalSchema {
    let orbital = |name: &str, page: &str, path: &str, trait_name: &str| {
        serde_json::json!({
            "name": name,
            "entity": { "name": format!("{name}Row"), "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": trait_name, "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": trait_name }]] }
                ] } }],
            "pages": [{ "name": page, "path": path, "traits": [{ "ref": trait_name }] }]
        })
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            orbital("Home", "HomePage", "/items/:id", "HomeTrait"),
            orbital("Settings", "SettingsPage", "/items/new", "SettingsTrait")
        ]
    })))
    .unwrap()
}

/// A route opens its most specific page across every orbital (EXEC-ENDPOINT-3): the current orbital's `/items/:id`
/// does not shadow another orbital's literal `/items/new`.
#[test]
fn navigate_to_ranks_the_route_across_every_orbital() {
    let schema = items_schema();
    let mut core = opened(schema);
    assert_eq!(core.current_page.as_deref(), Some("HomePage"));
    go(&mut core, "/items/new", None);
    assert_eq!(core.current_orbital_idx, 1);
    assert_eq!(core.current_page.as_deref(), Some("SettingsPage"));
    go(&mut core, "/items/7", None);
    assert_eq!(core.current_orbital_idx, 0);
    assert_eq!(core.current_page.as_deref(), Some("HomePage"));
    assert_eq!(core.route_params.get("id"), Some(&Value::string("7")), "control: a value opens the parameter page");
}

/// A dispatch the kernel refuses is reported, never dropped silently.
#[test]
fn a_refused_dispatch_is_reported() {
    let schema = peer_buttons_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.drive_blocking("CLICK", Some("NoSuchTrait"), Value::Null);
    assert!(matches!(core.status_message, Some((_, true))));
    core.status_message = None;
    core.drive_blocking("CLICK", Some("First"), Value::Null);
    assert!(
        core.status_message.is_none(),
        "control: an accepted dispatch reports nothing"
    );
}

fn routed_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "ListTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": "list" }]] }
                ] } },
                { "name": "DetailTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": "@payload.id", "subtitle": "@payload.tab" }]] }
                ] } }
            ],
            "pages": [
                { "name": "ListPage", "path": "/notes", "traits": [{ "ref": "ListTrait" }] },
                { "name": "DetailPage", "path": "/notes/:id", "traits": [{ "ref": "DetailTrait" }] }
            ]
        }]
    })))
    .unwrap()
}

fn main_prop(core: &ClientCore, key: &str) -> Vec<String> {
    core.page_main_contents()
        .iter()
        .map(|c| match c.props.as_object().and_then(|o| o.get(key)) {
            Some(Value::String(t)) => t.to_string(),
            _ => String::new(),
        })
        .collect()
}

/// A page mount runs only that page's traits, with the route params (and the navigate
/// params, which win) as the INIT payload, as the web router's `initPayload` does.
#[test]
fn a_page_mount_inits_only_its_traits_with_the_route_params() {
    let schema = routed_schema();
    let mut core = opened(schema);
    assert!(core.trait_content.contains_key("ListTrait"));
    assert!(
        !core.trait_content.contains_key("DetailTrait"),
        "control: another page's trait is not mounted"
    );

    go(&mut core, "/notes/42", None);
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"));
    assert_eq!(main_prop(&core, "title"), ["42"]);

    let mut params = ValueMap::default();
    params.insert("id".into(), Value::string("7"));
    params.insert("tab".into(), Value::string("history"));
    go(&mut core, "/notes/42", Some(Value::object(params)));
    assert_eq!(
        main_prop(&core, "title"),
        ["7"],
        "an explicit navigate param wins over the route"
    );
    assert_eq!(main_prop(&core, "subtitle"), ["history"]);
}

/// A `navigate` effect with `replace` and a `?query` path rewrites the open page's address in place: the page stays,
/// nothing mounts again. Control: the same effect without `replace` leaves the address alone.
#[test]
fn a_replace_navigate_effect_rewrites_the_open_address_and_control_without_replace_does_not() {
    let navigate = |replace: Option<bool>| orbital_core_base::client_effect::ClientEffect::Navigate {
        path: "?open=x".into(),
        params: None,
        options: Some(orbital_core_base::client_effect::NavigateOptions { crumb: None, replace, external: None }),
    };
    let mut core = opened(routed_schema());
    go(&mut core, "/notes/42", None);
    core.execute_client_effect(navigate(None), "T");
    core.run_blocking();
    assert_eq!(core.page_path.as_deref(), Some("/notes/42"), "control: no replace, the same page and params open nothing");
    core.mounting_traits = vec!["Marker".to_string()];
    core.execute_client_effect(navigate(Some(true)), "T");
    core.run_blocking();
    assert_eq!(core.mounting_traits, ["Marker"], "a rewrite in place begins no mount");
    assert_eq!(core.page_path.as_deref(), Some("/notes/42?open=x"));
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"));
    assert_eq!(main_prop(&core, "title"), ["42"], "the page is not mounted again");
}

fn localized_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "locales": ["en", "ar", "sl"],
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "HomeTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": ["default", "@payload.locale", "plain"] }]] }
                ] } }
            ],
            "pages": [
                { "name": "HomePage", "path": "/home", "traits": [{ "ref": "HomeTrait" }] },
                { "name": "HomeLocalePage", "path": "/:locale/home", "traits": [{ "ref": "HomeTrait" }] }
            ]
        }]
    })))
    .unwrap()
}

/// One trait named by a plain page and by the same page under a locale segment: moving between the two pages starts
/// the trait again with the route params of the page opened, and the viewer's locale follows the route.
#[test]
fn a_trait_two_pages_name_starts_again_with_the_params_of_the_page_opened() {
    let schema = localized_schema();
    let mut core = opened(schema);
    assert_eq!(main_prop(&core, "title"), ["plain"], "the plain page carries no locale param");
    assert_eq!(core.locale().as_deref(), Some("en"));

    go(&mut core, "/ar/home", None);
    assert_eq!(main_prop(&core, "title"), ["ar"]);
    assert_eq!(core.locale().as_deref(), Some("ar"));

    go(&mut core, "/sl/home", None);
    assert_eq!(main_prop(&core, "title"), ["sl"]);
    assert_eq!(core.locale().as_deref(), Some("sl"));

    go(&mut core, "/home", None);
    assert_eq!(main_prop(&core, "title"), ["plain"], "back on the plain page the param is gone");
    assert_eq!(core.locale().as_deref(), Some("sl"), "a path naming no locale keeps the viewer's locale");

    go(&mut core, "/zz/home", None);
    assert_eq!(main_prop(&core, "title"), ["zz"], "edge: a segment that is no declared locale still reaches the trait as the param");
    assert_eq!(core.locale().as_deref(), Some("sl"), "edge: and the viewer's locale stays the one it had");
}

/// `navigate-back` returns to the previous page and its params; with no history it stays.
#[test]
fn navigate_back_returns_to_the_previous_page() {
    let schema = routed_schema();
    let mut core = opened(schema);
    go(&mut core, "/notes/1", None);
    go(&mut core, "/notes/2", None);
    back(&mut core);
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"));
    assert_eq!(core.route_params.get("id"), Some(&Value::string("1")));
    back(&mut core);
    assert_eq!(core.current_page.as_deref(), Some("ListPage"));
    assert!(core.route_params.is_empty());
    core.take_painted();
    back(&mut core);
    assert_eq!(
        core.current_page.as_deref(),
        Some("ListPage"),
        "control: nothing to go back to keeps the page"
    );
    assert!(core.route_params.is_empty());
}

/// A navigate to the page already open with the same params is no new mount, as the web's page mount key
/// (page and params) holds it; new params or another page are a new mount.
#[test]
fn a_navigate_to_the_open_page_with_the_same_params_mounts_nothing() {
    let schema = routed_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    go(&mut core, "/notes/42", None);
    core.take_painted();
    go(&mut core, "/notes/42", None);
    assert!(!core.take_painted(), "the same page and params continue the mount");
    go(&mut core, "/notes/43", None);
    assert!(core.take_painted(), "control: new params are a new mount");
    go(&mut core, "/notes", None);
    assert!(core.take_painted(), "control: another page is a new mount");
}

/// A `navigate` effect mounts the page it lands on, in the same blocking dispatch.
#[test]
fn a_navigate_effect_mounts_the_page_it_lands_on() {
    let mut schema = routed_schema();
    let list: &mut serde_json::Value =
        &mut serde_json::to_value(&schema.orbitals[0].traits[0]).unwrap();
    list["stateMachine"]["transitions"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!(
            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["navigate", "/notes/9"]] }
        ));
    schema.orbitals[0].traits[0] = from_json_value(&list).unwrap();
    let mut core = opened(schema);
    core.drive_blocking("OPEN", Some("ListTrait"), Value::Null);
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"));
    assert_eq!(main_prop(&core, "title"), ["9"], "the blocking dispatch mounted it");
}

fn ticking_schema(ticks: serde_json::Value) -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "t",
        "typeContractVersion": 1, "orbitals": [{
            "name": "O",
            "entity": { "name": "E", "persistence": "runtime", "fields": [] },
            "traits": [{
                "name": "T",
                "linkedEntity": "E",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [],
                    "transitions": []
                },
                "ticks": ticks
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "T" }] }]
        }]
    })))
    .unwrap()
}

fn kernel_core(ticks: serde_json::Value) -> ClientCore {
    let mut core = opened(ticking_schema(ticks));
    core.take_painted();
    core
}

#[test]
fn a_frame_tick_runs_through_the_kernel_frame_on_every_host_frame() {
    let ticks = serde_json::json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }]);
    let twin = crate::embed::EmbeddedKernel::new(ticking_schema(ticks.clone()), "twin", crate::support::SCHEDULER).unwrap();
    twin.remount(vec!["T".to_string()]).unwrap();
    let wire = twin
        .frame(0)
        .unwrap()
        .expect("the embedded kernel's frame fires it");
    assert_eq!(wire.fired.len(), 1);
    let mut core = kernel_core(ticks);
    assert!(core.has_ticks());
    assert!(
        core.drive_ticks_blocking(),
        "the client core fires the same tick through the same frame"
    );
    assert!(core.drive_ticks_blocking());
}

#[test]
fn exec_tick_4_control_a_host_that_reports_the_trait_off_screen_pauses_its_visible_tick() {
    let ticks = serde_json::json!([{ "name": "f", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]);
    let schema = ticking_schema(ticks);
    let name = schema.orbitals[0].traits[0].trait_name().expect("the fixture's trait").to_string();
    let mut core = kernel_core(serde_json::json!([{ "name": "f", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]));
    core.post(ClientIn::Shown { trait_name: name, output: TraitOutput::OffScreen });
    core.run_blocking();
    core.take_painted();
    assert!(!core.drive_ticks_blocking(), "the kernel skips a [visible] tick of a trait reported off screen");
}

#[test]
fn split_frame_processes_the_local_tick_before_settlement() {
    let ticks = serde_json::json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }]);
    let mut core = kernel_core(ticks);
    assert_eq!(core.next_wake_in_ms(), Some(0), "the frame tick is due");
    core.post(ClientIn::Wake { picture: true });
    let calls = core.run();
    assert!(calls.is_empty(), "a local tick has no server leg");
    core.run_blocking();
    assert!(core.status_message.is_none());
}

#[test]
fn control_an_interval_tick_waits_out_its_interval_a_tickless_orbital_runs_nothing_and_a_bridge_core_runs_no_ticks(
) {
    let mut slow =
        kernel_core(serde_json::json!([{ "name": "slow", "interval": "1h", "effects": [["log", "tick"]] }]));
    assert!(slow.has_ticks());
    assert!(!slow.drive_ticks_blocking());
    assert!(!slow.drive_ticks_blocking(), "still inside the hour");
    let mut tickless = kernel_core(serde_json::json!([]));
    assert!(!tickless.has_ticks());
    assert!(!tickless.drive_ticks_blocking());
    let mut bare = ClientCore::new(
        ticking_schema(serde_json::json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }])),
        None, crate::support::SCHEDULER
    );
    assert!(
        !bare.drive_ticks_blocking(),
        "a core that was never started runs no ticks"
    );
}

#[test]
fn exec_tick_4_a_visible_tick_runs_whether_or_not_its_trait_has_rendered_output_on_a_host_with_no_viewport() {
    let ticks = serde_json::json!([{ "name": "v", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]);
    let mut core = kernel_core(ticks.clone());
    assert!(
        core.drive_ticks_blocking(),
        "a presence group with no rendered output is not off screen"
    );
    core.trait_content.insert("T".into(), Value::Null);
    assert!(
        core.drive_ticks_blocking(),
        "the trait's output is on screen"
    );
    core.trait_content.shift_remove("T");
    assert!(core.drive_ticks_blocking(), "no output again: still not off screen");
    let mut always =
        kernel_core(serde_json::json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }]));
    assert!(
        always.drive_ticks_blocking(),
        "control: a tick that is not [visible] needs no presence"
    );
}

#[test]
fn the_mount_scopes_the_tick_clock_of_a_client_kernel_core() {
    let ticks = serde_json::json!([{ "name": "f", "interval": "frame", "effects": [["log", "tick"]] }]);
    let mut value = serde_json::to_value(ticking_schema(ticks)).unwrap();
    let other = serde_json::json!({
        "name": "Other", "linkedEntity": "E",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] }
    });
    value["orbitals"][0]["traits"].as_array_mut().unwrap().push(other);
    value["orbitals"][0]["pages"] = serde_json::json!([
        { "name": "OtherPage", "path": "/other", "isInitial": true, "traits": [{ "ref": "Other" }] },
        { "name": "TPage", "path": "/t", "traits": [{ "ref": "T" }] }
    ]);
    let mut core = opened(from_json_value(&value).unwrap());
    core.take_painted();
    assert!(!core.drive_ticks_blocking(), "T is not in the mount");
    go(&mut core, "/t", None);
    core.take_painted();
    assert!(core.drive_ticks_blocking(), "mounting T starts its ticks");
}

fn picked_completion(key: Option<&str>) -> HostAskCompletion {
    HostAskCompletion {
        trait_name: "RenderTrait".into(),
        entity_id: None,
        key: key.map(Into::into),
        success: Some("PICKED".into()),
        failure: Some("FAILED".into()),
        on_message: None,
        cancelled: None,
        reply: None,
        os_answer: None,
    }
}

/// EXEC-DIST-13: a client host's answer reaches the success route with the op's fields plus `key`
/// (G-ORBITAL-SHELL-RUST-062), through base's one `return_route`.
#[test]
fn a_client_hosts_answer_fires_the_success_route_with_the_ops_fields_and_the_key() {
    let answer = from_json_value::<Value>(&serde_json::json!({ "files": [{ "name": "a.png", "size": 3 }] })).unwrap();
    let (event, payload) = host_ask_route(&picked_completion(Some("pick")), &HostAskOutcome::Ok { ok: answer }).unwrap();
    assert_eq!(event, "PICKED");
    let fields = payload.as_object().expect("an object payload");
    assert_eq!(fields.get("key"), Some(&Value::string("pick")));
    assert!(fields.get("files").and_then(|v| v.as_list()).is_some_and(|files| files.len() == 1));
}

#[test]
fn control_a_client_hosts_refusal_fires_the_failure_route_with_error_kind_and_key() {
    let refused = HostAskOutcome::Refused { error: "no action".into(), kind: "unavailable".into() };
    let (event, payload) = host_ask_route(&picked_completion(Some("pick")), &refused).unwrap();
    assert_eq!(event, "FAILED");
    let fields = payload.as_object().expect("an object payload");
    assert_eq!(fields.get("error"), Some(&Value::string("no action")));
    assert_eq!(fields.get("kind"), Some(&Value::string("unavailable")));
    assert_eq!(fields.get("key"), Some(&Value::string("pick")));
}

#[test]
fn host_asks_preserve_order_args_and_kernel_completion_for_the_client_host() {
    let mut core = ClientCore::new(render_ui_schema(), None, crate::support::SCHEDULER);
    let completion = HostAskCompletion {
        trait_name: "RenderTrait".into(),
        entity_id: Some("row-1".into()),
        key: Some("audio".into()),
        success: Some("PLAYED".into()),
        failure: Some("FAILED".into()),
        on_message: None,
        cancelled: None,
        reply: None,
        os_answer: None,
    };
    core.execute_client_effect(
        ClientEffect::HostAsk {
            op: "audio/play-sound".into(),
            args: vec![Value::string("jump")],
            completion: Some(completion.clone()),
        },
        "RenderTrait",
    );
    core.execute_client_effect(
        ClientEffect::HostAsk {
            op: "audio/stop-music".into(),
            args: Vec::new(),
            completion: None,
        },
        "RenderTrait",
    );
    assert_eq!(core.pending_host_asks.len(), 2);
    assert_eq!(core.pending_host_asks[0].source_trait, "RenderTrait");
    assert_eq!(core.pending_host_asks[0].op, "audio/play-sound");
    assert_eq!(core.pending_host_asks[0].args, [Value::string("jump")]);
    assert_eq!(core.pending_host_asks[0].completion, Some(completion));
    assert_eq!(core.pending_host_asks[1].op, "audio/stop-music");
    assert!(core.pending_host_asks[1].args.is_empty());
}

#[test]
fn host_completion_returns_to_its_authored_trait() {
    let schema = client_render_ui_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    let completion = HostAskCompletion {
        trait_name: "RenderTrait".into(),
        success: Some("SHOW".into()),
        ..Default::default()
    };
    let mut payload = ValueMap::default();
    payload.insert("title".into(), Value::string("Played"));
    core.post_host_completion(&completion, "SHOW", Value::object(payload))
        .unwrap();
    core.run_blocking();
    assert_eq!(core.current_state, "shown");
    assert_eq!(
        core.ui_slots["main"][0]
            .props
            .as_object()
            .and_then(|props| props.get("title")),
        Some(&Value::string("Played"))
    );
}

/// A page mount opens the page's concrete path, so the host can announce that route's `$MOUNT` (EXEC-SEED-7).
#[test]
fn a_page_mount_opens_the_concrete_path_of_its_page() {
    let schema = routed_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    go(&mut core, "/notes/42", None);
    assert_eq!(
        core.page_path.as_deref(),
        Some("/notes/42"),
        "the :id segment is filled from the route"
    );
    let mut params = ValueMap::default();
    params.insert("id".into(), Value::string("7"));
    go(&mut core, "/notes/42", Some(Value::object(params)));
    assert_eq!(core.page_path.as_deref(), Some("/notes/42"), "edge: the page stays at the address it was opened at");
    assert_eq!(
        core.route_params.get("id"),
        Some(&Value::string("7")),
        "edge: an explicit navigate param wins the payload"
    );
}

#[test]
fn control_a_pattern_without_params_is_its_own_route() {
    let mut core = ClientCore::new(routed_schema(), None, crate::support::SCHEDULER);
    go(&mut core, "/notes", None);
    assert_eq!(core.page_path.as_deref(), Some("/notes"));
    assert_eq!(core.current_page.as_deref(), Some("ListPage"));
}

/// A page mount runs the traits the page lists AND the ones they embed through `@trait.X`
/// (EXEC-EVAL-9), as the web's route mount does; a trait no page trait embeds stays unmounted.
#[test]
fn a_page_mount_also_inits_the_traits_its_traits_embed() {
    let init = |title: &str, extra: serde_json::Value| {
        serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT",
            "effects": [["render-ui", "main", { "type": "stack", "children": extra, "title": title }]] }])
    };
    let machine = |transitions: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Host", "dispatch": "client", "stateMachine": machine(init("host", serde_json::json!(["@trait.Child"]))) },
                { "name": "Child", "dispatch": "client", "stateMachine": machine(init("child", serde_json::json!([]))) },
                { "name": "Stray", "dispatch": "client", "stateMachine": machine(init("stray", serde_json::json!([]))) }
            ],
            "pages": [{ "name": "HostPage", "path": "/host", "traits": [{ "ref": "Host" }] }]
        }]
    })))
    .unwrap();
    let core = opened(schema);
    assert!(core.trait_content.contains_key("Host"));
    assert!(
        core.trait_content.contains_key("Child"),
        "the embedded trait is mounted with its page"
    );
    assert!(
        !core.trait_content.contains_key("Stray"),
        "control: a trait no page trait embeds is not mounted"
    );
}

/// A page whose only trait renders a bare `(render-ui main "@trait.Child")` shows the embedded trait's content: the
/// host's `main` entry is the embed reference, and the embedded trait (mounted with the page) is spliceable.
#[test]
fn a_bare_trait_embed_render_is_a_main_entry_that_names_the_embedded_trait() {
    let machine = |effect: serde_json::Value| {
        serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [effect] }] })
    };
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Host", "dispatch": "client", "stateMachine": machine(serde_json::json!(["render-ui", "main", "@trait.Child"])) },
                { "name": "Child", "dispatch": "client", "stateMachine": machine(serde_json::json!(["render-ui", "main", { "type": "page-header", "title": "child" }])) }
            ],
            "pages": [{ "name": "HostPage", "path": "/host", "traits": [{ "ref": "Host" }] }]
        }]
    })))
    .unwrap();
    let core = opened(schema);
    let main = core.page_main_contents();
    assert_eq!(
        main.len(),
        1,
        "the embed reference is the host's main entry"
    );
    assert_eq!(main[0].props.as_str(), Some("@trait.Child"));
    assert_eq!(main[0].source_trait.as_deref(), Some("Host"));
    assert!(
        core.trait_content.contains_key("Child"),
        "the embedded trait's content is there to splice"
    );
    // control: an object pattern still parses by its type, and a non-reference string is no pattern.
    assert!(core
        .parse_pattern(&from_json_str("{\"type\":\"page-header\"}").unwrap())
        .is_some());
    assert!(core.parse_pattern(&Value::string("plain text")).is_none());
}

/// A client-role core paints `i18n/t` from the catalogs installed in its kernel before the first INIT; without them
/// the same page paints no message (the control).
#[test]
fn a_client_core_paints_i18n_from_the_catalogs_installed_in_its_kernel() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "Site",
        "typeContractVersion": 1,
        "locales": ["en"],
        "orbitals": [{
            "name": "Home",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "HomePage", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                    "effects": [["render-ui", "main", { "type": "page-header", "title": ["i18n/t", "site:hero.title"] }]] }]
            } }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "HomePage" }] }]
        }]
    })))
    .unwrap();
    let title_with = |messages: bool| {
        let mut schema = schema.clone();
        if messages {
            schema.messages = Some(std::collections::BTreeMap::from([(
                "en".to_string(),
                std::collections::BTreeMap::from([("site:hero.title".to_string(), "Hello".to_string())]),
            )]));
        }
        let core = opened(schema);
        main_prop(&core, "title")
    };
    assert_eq!(title_with(true), ["Hello"]);
    assert_eq!(title_with(false), [""], "control: no catalogs, no message");
}

fn init_response(rejections: serde_json::Value) -> EventResponse {
    from_json_value(&(serde_json::json!({ "success": true, "rejections": rejections })))
        .unwrap()
}

/// A trait whose INIT effect fails is named on the page, as the web names it.
#[test]
fn a_trait_whose_init_fails_to_start_paints_the_mount_error() {
    let schema = peer_buttons_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.process_response(
        "INIT",
        Some("First".to_string()),
        init_response(serde_json::json!([
            { "code": "effect-failed", "trait": "First", "event": "INIT", "error": "set refused" }
        ])),
    );
    let fault = core.mount_fault.clone().expect("the failure is kept");
    assert_eq!(fault.trait_name, "First");
    assert_eq!(fault.message, "set refused");
    let content = core.mount_fault_content().expect("painted as error-state");
    assert_eq!(content.pattern, "error-state");
    assert_eq!(
        get_string(&content.props, "title").as_deref(),
        Some("First failed to start")
    );
    assert_eq!(
        get_string(&content.props, "message").as_deref(),
        Some("set refused")
    );
    assert_eq!(
        get_string(&content.props, "data-testid").as_deref(),
        Some(TRAIT_MOUNT_ERROR_TESTID)
    );
    core.begin_mount(vec!["First".to_string()]);
    assert!(core.mount_fault.is_none(), "a new mount clears the failure");
}

/// Control: an INIT with no failed effect, and a failed later event, keep no mount error.
#[test]
fn a_clean_init_and_a_failed_later_event_keep_no_mount_error() {
    let schema = peer_buttons_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.process_response(
        "INIT",
        Some("First".to_string()),
        init_response(serde_json::json!([])),
    );
    assert!(core.mount_fault.is_none());
    core.process_response(
        "CLICK",
        Some("First".to_string()),
        init_response(serde_json::json!([
            { "code": "effect-failed", "trait": "First", "error": "later" }
        ])),
    );
    assert!(core.mount_fault.is_none());
}

/// A server answer's emit is never re-dispatched by a core on the client kernel, whether the client program leaves its
/// emitter to the server or declares it: the kernel's fold delivered it (G-ORBITAL-SHELL-RUST-071).
#[test]
fn a_server_answers_emit_is_not_requeued_for_the_client() {
    let schema = peer_buttons_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    let answer = |emitter: &str| -> EventResponse {
        from_json_value(&(serde_json::json!({
            "success": true,
            "emittedEvents": [{ "event": "DONE", "source": { "trait": emitter } }]
        })))
        .unwrap()
    };
    core.process_response("INIT", None, answer("MockDataMockSeed"));
    assert!(core.pending_events.is_empty());
    assert!(core.status_message.is_none());
    core.process_response("INIT", None, answer("First"));
    assert!(core.pending_events.is_empty(), "a declared emitter's emit was delivered by the fold too");
}

/// A refused mount round trip names the entering traits and keeps the message.
#[test]
fn a_refused_mount_names_the_trait_the_kernel_named() {
    let schema = peer_buttons_schema();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.begin_mount(vec!["First".to_string(), "Missing".to_string()]);
    let seed = |name: &str| crate::effects::response::MountSeed {
        r#trait: name.into(),
        event: crate::effects::response::LifecycleEvent::Init,
    };
    core.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("First"), seed("Missing")], payload: None });
    core.run_blocking();
    let fault = core.mount_fault.clone().expect("kept");
    assert_eq!(fault.trait_name, "Missing");
    assert_eq!(core.status_message, Some((format!("Error: {}", fault.message), true)));
}

#[test]
fn control_a_mount_failure_naming_no_trait_names_the_entering_ones() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.begin_mount(vec!["First".to_string(), "Second".to_string()]);
    core.fail_mount(None, "unreachable".to_string());
    assert_eq!(core.mount_fault.expect("kept").trait_name, "First, Second");
}

#[test]
fn route_precedence_navigate_opens_a_literal_page_declared_after_its_param_sibling() {
    let mut schema = two_page_schema();
    schema.orbitals[0].pages.as_mut().unwrap().push(
        from_json_value(&(serde_json::json!({ "name": "TreePage", "path": "/notes/tree", "traits": [{ "ref": "ListTrait" }] }))).unwrap(),
    );
    let mut core = opened(schema);
    go(&mut core, "/notes/tree", None);
    assert_eq!(core.current_page.as_deref(), Some("TreePage"));
    go(&mut core, "/notes/42", None);
    assert_eq!(core.current_page.as_deref(), Some("DetailPage"), "control: another segment still opens the param page");
}

/// A boot endpoint page (empty path) is not a route: `/` opens the orbital whose route is `/`, never the boot page.
#[test]
fn a_boot_page_is_never_a_navigation_target() {
    let mut value = serde_json::to_value(two_orbital_schema()).unwrap();
    value["orbitals"][0]["pages"] = serde_json::json!([{
        "name": "HomeBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "HomeTrait" }]
    }]);
    value["orbitals"][1]["pages"][0]["path"] = serde_json::json!("/");
    let schema: OrbitalSchema = from_json_value(&value).unwrap();
    let mut core = opened(schema);
    assert_eq!(
        (core.current_orbital_idx, core.current_page.as_deref()),
        (1, Some("SettingsPage")),
        "the app opens on the first route page, never a boot page"
    );
    go(&mut core, "/home", None);
    assert_eq!(
        core.status_message.as_ref().map(|(_, error)| *error),
        Some(true),
        "control: a path no route declares is still refused"
    );
    core.set_orbital(0);
    assert_eq!(core.current_page, None, "a boot page is not an orbital's route");
}

#[cfg(feature = "client-http")]
mod host_feed {
    use super::*;
    use crate::client::http::SyncServerBridge;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    const KEYED_COMPLETION: &str = r#"{"type":"dispatch","orbitalName":"Main","request":{"event":"SHOW","targetTrait":"RenderTrait","entityId":"singleton"},"response":{"success":true,"transitioned":true,"states":{"RenderTrait":"shown"},"clientEffectsByTrait":[{"traitName":"RenderTrait","effect":["render-ui","main",{"type":"page-header","title":"from the host"}]}]},"timestamp":1}"#;
    const BUS: &str = r#"{"type":"bus","event":"SHOW"}"#;
    const PEER_SAVED: &str = r#"{"type":"bus","event":"SAVED","payload":{"title":"from a peer"},"source":{"orbital":"Main","trait":"Writer"},"timestamp":3}"#;
    const FAILED: &str = r#"{"type":"dispatch","orbitalName":"Main","request":{"event":"SHOW","targetTrait":"RenderTrait"},"response":{"success":false,"error":"refused","states":{"RenderTrait":"shown"}},"timestamp":2}"#;

    fn host(frame: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                let Ok(mut connection) = connection else { return };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(connection.try_clone().unwrap());
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" || line.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                length = value.trim().parse().unwrap();
                            }
                        }
                    }
                    // A connection closed with unread input is reset, and the reset can overtake the answer.
                    reader.read_exact(&mut vec![0; length]).unwrap();
                    let (kind, body) = if request.starts_with("POST /api/orbitals/register") {
                        ("application/json", "{}".to_string())
                    } else if request.starts_with("POST /api/events/ticket") {
                        ("application/json", r#"{"ticket":"t1"}"#.to_string())
                    } else if request.starts_with("GET /api/events") {
                        ("text/event-stream", format!("id: boot-1\ndata: {frame}\n\n"))
                    } else {
                        ("application/json", String::new())
                    };
                    let _ = write!(connection, "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                });
            }
        });
        url
    }

    fn window(frame: &'static str) -> (ClientCore, bool) {
        window_of(render_ui_schema(), frame, None)
    }

    /// `render_ui_schema` plus a `Writer` whose `SAVED` the render trait listens to as `SHOW`.
    fn listening_schema() -> OrbitalSchema {
        from_json_value(&(serde_json::json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Writer",
                    "emits": [{ "event": "SAVED", "scope": "external" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                    }
                }, {
                    "name": "RenderTrait", "dispatch": "client",
                    "listens": [{ "event": "SAVED", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Writer" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            {
                                "from": "idle", "to": "shown", "event": "SHOW",
                                "effects": [["render-ui", "main", { "type": "page-header", "title": "@payload.title" }]]
                            }
                        ]
                    }
                }]
            }]
        })))
        .unwrap()
    }

    /// The booted window and whether the boot already painted: a frame that arrives during boot is that paint, so
    /// [`heard`] counts it instead of waiting for a second one.
    fn window_of(schema: OrbitalSchema, frame: &'static str, active: Option<&str>) -> (ClientCore, bool) {
        let bridge: Arc<dyn crate::client::bridge::ServerBridge> = Arc::new(SyncServerBridge::new(host(frame)));
        let mut core = ClientCore::new(schema, Some(bridge), crate::support::SCHEDULER);
        if let Some(active) = active {
            core.set_active_trait(active);
        }
        core.start(None);
        core.run_blocking();
        let painted = core.take_painted();
        (core, painted)
    }

    fn heard(core: &mut ClientCore, booted_painted: bool) -> bool {
        if booted_painted {
            return true;
        }
        for _ in 0..50 {
            core.run_blocking();
            if core.take_painted() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    /// Run the window until `folded` holds: the frame's own effect is the signal, never a paint, which the boot makes too.
    fn heard_until(core: &mut ClientCore, folded: impl Fn(&ClientCore) -> bool) -> bool {
        for _ in 0..50 {
            core.run_blocking();
            core.take_painted();
            if folded(core) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    #[test]
    fn a_keyed_completion_pushed_to_the_window_folds_into_its_state_and_paint() {
        let (mut core, _) = window(KEYED_COMPLETION);
        assert!(heard_until(&mut core, |core| core.current_state == "shown"), "the dispatch frame reached the window");
        assert_eq!(core.current_state, "shown");
        let title = core.ui_slots.get("main").and_then(|slot| slot.first()).and_then(|content| content.props.as_object()?.get("title").cloned());
        assert_eq!(title, Some(Value::string("from the host")));
    }

    /// Orbital_Core §6: a persist another client made reaches this client's listeners, as the web host hands it to
    /// `deliverToListeners` (G-ORBITAL-CORE-233).
    #[test]
    fn a_peer_persist_pushed_to_the_window_runs_its_listener() {
        let (mut core, _) = window_of(listening_schema(), PEER_SAVED, Some("RenderTrait"));
        assert!(heard_until(&mut core, |core| core.current_state == "shown"), "the bus frame reached the window");
        assert_eq!(core.current_state, "shown");
        let title = core.ui_slots.get("main").and_then(|slot| slot.first()).and_then(|content| content.props.as_object()?.get("title").cloned());
        assert_eq!(title, Some(Value::string("from a peer")));
    }

    #[test]
    fn control_a_bus_frame_no_trait_listens_to_changes_nothing() {
        let (mut core, painted) = window(BUS);
        assert!(heard(&mut core, painted), "the bus frame reached the window");
        assert_ne!(core.current_state, "shown");
        assert!(core.ui_slots.get("main").is_none());
    }

    #[test]
    fn control_a_failed_host_dispatch_applies_nothing() {
        let (mut core, painted) = window(FAILED);
        assert!(heard(&mut core, painted));
        assert_ne!(core.current_state, "shown");
        assert!(core.status_message.is_none());
    }
}

struct BlogFile(std::sync::atomic::AtomicUsize);

impl crate::LazySource for BlogFile {
    fn read(&self, file: &str) -> Result<crate::LazyProgram, String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if file != "lazy/Blog.orb" {
            return Err(format!("no file {file}"));
        }
        let schema = from_json_value(&(serde_json::json!({
            "name": "BlogProgram",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Blog",
                "entity": { "name": "Post", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "BlogTrait", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": "blog" }]] }]
                } }],
                "pages": [{ "name": "BlogPage", "path": "/blog", "traits": [{ "ref": "BlogTrait" }] }]
            }]
        })))
        .map_err(|e| e.to_string())?;
        Ok(crate::LazyProgram { schema })
    }
}

fn schema_with_a_lazy_blog() -> OrbitalSchema {
    let mut schema = two_page_schema();
    schema.lazy_pages = Some(vec![from_json_value(&(serde_json::json!(
        { "path": "/blog", "name": "BlogPage", "orbital": "Blog", "orbRef": "lazy/Blog.orb" }
    )))
    .unwrap()]);
    schema
}

/// EXEC-LOAD-2, as the web's preview opens a lazy page: a path a lazy page matches loads that page's program into the
/// client kernel once, and the client enters its page.
#[test]
fn navigating_to_a_lazy_page_loads_its_program_once_and_enters_its_page() {
    let schema = schema_with_a_lazy_blog();
    let source = Arc::new(BlogFile(std::sync::atomic::AtomicUsize::new(0)));
    let lazy: Arc<dyn crate::LazySource> = source.clone();
    let mut core = ClientCore::reading(schema, None, Some(lazy), crate::config::ProgramHalves::Whole, crate::support::SCHEDULER);
    core.start(None);
    core.run_blocking();
    go(&mut core, "/blog", None);
    assert_eq!(core.current_page.as_deref(), Some("BlogPage"), "{:?}", core.status_message);
    assert!(core.mount_fault.is_none(), "the lazy page mounts");
    go(&mut core, "/notes", None);
    assert_eq!(core.current_page.as_deref(), Some("ListPage"));
    go(&mut core, "/blog", None);
    assert_eq!(core.current_page.as_deref(), Some("BlogPage"), "a lazy page opened again");
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1, "its program is read once");
    go(&mut core, "/nowhere", None);
    assert_eq!(core.current_page.as_deref(), Some("BlogPage"), "control: an unknown path keeps the page");
}

#[test]
fn control_a_lazy_page_with_no_lazy_source_keeps_the_page_and_says_why() {
    let schema = schema_with_a_lazy_blog();
    let mut core = opened(schema);
    go(&mut core, "/blog", None);
    assert_eq!(core.current_page.as_deref(), Some("ListPage"));
    let (message, error) = core.status_message.clone().expect("a status");
    assert!(error && message.contains("lazy/Blog.orb"), "{message}");
}

/// G-ORBITAL-SHELL-RUST-071: a mount whose seed emits on INIT, to a listener and to its own arm. The kernel delivers both
/// in the mount's cascade, so the settled mount queues nothing for the host to dispatch again (the web replays none):
/// a second run reset dj-set's `Live` load, so its first track never loaded.
fn emit_on_init_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [
                { "name": "id", "type": "string" }, { "name": "count", "type": "number" }] },
            "traits": [
                { "name": "Emitter", "linkedEntity": "Note",
                  "emits": [{ "event": "X", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Note", { "emit": { "success": "GOT" } }]] },
                        { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "X", {}]] }] } },
                { "name": "Listener", "dispatch": "client",
                  "listens": [{ "event": "X", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Emitter" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "HEARD",
                          "effects": [["set", "@entity.count", ["+", ["default", "@entity.count", 0], 1]]] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Emitter" }, { "ref": "Listener" }] }]
        }]
    })))
    .unwrap()
}

fn count_of(kernel: &ClientKernel, trait_name: &str) -> Option<f64> {
    serde_json::to_value(kernel.snapshot_trait(trait_name, None).entity).unwrap().get("count").and_then(|v| v.as_f64())
}

#[test]
fn a_settled_mount_never_queues_the_emits_its_cascade_delivered() {
    let schema = emit_on_init_schema();
    let server = crate::client::bridge::KernelBridge::new(schema.clone(), crate::support::SCHEDULER).unwrap();
    let bridge: Arc<dyn crate::client::bridge::ServerBridge> = Arc::new(server);
    let mut core = ClientCore::new(schema, Some(bridge), crate::support::SCHEDULER);
    core.start(None);
    core.run_blocking();
    assert!(core.pending_events.is_empty(), "queued replay: {:?}", core.pending_events);
    assert_eq!(count_of(core.kernel().unwrap(), "Listener"), Some(1.0), "the listener ran once");
}

/// A `?query` navigate with no page open fails its input, and that input mounted nothing: what the trait painted in the
/// same step stays (the drawer a record view opens). Control: the failed input still reports its error.
#[test]
fn a_failed_query_navigate_with_no_page_keeps_the_steps_paint_and_control_reports_the_error() {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Drawer", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                    "transitions": [
                        { "from": "closed", "to": "closed", "event": "INIT" },
                        { "from": "closed", "to": "open", "event": "VIEW", "effects": [
                            ["navigate", "?open=x", {}, { "replace": true }],
                            ["render-ui", "drawer", { "type": "drawer", "isOpen": true, "title": "Shown" }]
                        ] }
                    ]
                }
            }]
        }]
    }))
    .unwrap();
    let mut core = ClientCore::new(schema, None, crate::support::SCHEDULER);
    core.init_all_traits_blocking();
    core.drive_blocking("VIEW", Some("Drawer"), Value::object(ValueMap::default()));
    let drawer = core.ui_slots.get("drawer").map(Vec::len).unwrap_or(0);
    assert_eq!(drawer, 1, "the drawer the step painted stays: {:?}", core.ui_slots.keys().collect::<Vec<_>>());
    assert!(core.mount_fault.is_none(), "a navigate that opened nothing is no failed mount");
    assert!(core.status_message.as_ref().is_some_and(|(m, error)| *error && m.contains("no page is open")), "control: {:?}", core.status_message);
}

#[test]
fn report_presence_pauses_and_resumes_a_visible_tick() {
    let mut core = kernel_core(serde_json::json!([{ "name": "f", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]));
    let name = core.schema.orbitals[0].traits[0].trait_name().expect("the fixture's trait").to_string();
    core.report_presence(&[(name.as_str(), false)]);
    core.run_blocking();
    core.take_painted();
    assert!(!core.drive_ticks_blocking());
    core.report_presence(&[(name.as_str(), true)]);
    core.run_blocking();
    core.take_painted();
    assert!(core.drive_ticks_blocking());
}

#[test]
fn starting_a_client_posts_no_presence_and_an_unreported_trait_still_ticks() {
    let mut core = kernel_core(serde_json::json!([{ "name": "f", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]));
    assert!(core.shown_reported.is_empty(), "start seeds no presence report");
    assert!(core.drive_ticks_blocking(), "a trait no host reported is on screen by the kernel's default");
    let name = core.schema.orbitals[0].traits[0].trait_name().expect("the fixture's trait").to_string();
    core.report_presence(&[(name.as_str(), true)]);
    assert_eq!(core.shown_reported.get(&name), Some(&TraitOutput::OnScreen), "the first real report is still posted");
}

fn shared_pair_core() -> ClientCore {
    let mut value = serde_json::to_value(ticking_schema(
        serde_json::json!([{ "name": "f", "interval": "frame", "whileVisible": true, "effects": [["log", "tick"]] }]),
    ))
    .unwrap();
    value["orbitals"][0]["entity"]["shared"] = serde_json::json!(true);
    value["orbitals"][0]["traits"].as_array_mut().unwrap().push(serde_json::json!({
        "name": "U", "linkedEntity": "E",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] }
    }));
    let mut core = opened(from_json_value(&value).unwrap());
    core.take_painted();
    core
}

#[test]
fn a_shared_group_with_one_member_reported_off_screen_and_one_unreported_follows_the_kernel_default() {
    let mut core = shared_pair_core();
    core.report_presence(&[("T", false)]);
    core.run_blocking();
    core.take_painted();
    assert!(
        !core.drive_ticks_blocking(),
        "a painted member with nothing visible pauses the group; the unreported member adds no on-screen vote"
    );
    let mut control = shared_pair_core();
    control.report_presence(&[("T", false), ("U", false)]);
    control.run_blocking();
    control.take_painted();
    assert!(!control.drive_ticks_blocking(), "control: both members off screen pauses the tick");
    let mut visible = shared_pair_core();
    visible.report_presence(&[("T", false), ("U", true)]);
    visible.run_blocking();
    visible.take_painted();
    assert!(visible.drive_ticks_blocking(), "control: any visible member keeps the group on screen");
}

#[test]
fn presence_folds_raw_boxes() {
    let mut core = shared_pair_core();
    core.report_presence(&[("T", false), ("T", true), ("T", false)]);
    assert_eq!(core.shown_reported.get("T"), Some(&TraitOutput::OnScreen), "any visible box makes the trait visible");
}

#[test]
fn control_presence_folds_only_hidden_boxes_to_off_screen() {
    let mut core = shared_pair_core();
    core.report_presence(&[("T", false), ("T", false)]);
    assert_eq!(core.shown_reported.get("T"), Some(&TraitOutput::OffScreen));
    core.report_presence(&[]);
    assert_eq!(core.shown_reported.get("T"), Some(&TraitOutput::Absent), "a trait with no box is absent");
}

/// A transition's `navigate {external}` reaches the host's external-open queue and moves no page.
#[test]
fn a_transitions_external_navigate_reaches_the_hosts_open_queue() {
    let mut schema = routed_schema();
    let list: &mut serde_json::Value =
        &mut serde_json::to_value(&schema.orbitals[0].traits[0]).unwrap();
    list["stateMachine"]["transitions"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!(
            { "from": "idle", "to": "idle", "event": "OPEN_DOCS", "effects": [["navigate", "https://docs.test/a", null, { "external": true }]] }
        ));
    schema.orbitals[0].traits[0] = from_json_value(&list).unwrap();
    let mut core = opened(schema);
    go(&mut core, "/notes", None);
    let before = core.current_page.clone();
    core.drive_blocking("OPEN_DOCS", Some("ListTrait"), Value::Null);
    assert_eq!(core.pending_external_opens, vec!["https://docs.test/a".to_string()]);
    assert_eq!(core.current_page, before, "the app page is unchanged");
}

/// An external navigate leaves the app: the host opens the address, and the page stays where it was.
#[test]
fn an_external_navigate_is_handed_to_the_host_and_moves_no_page() {
    let external = orbital_core_base::client_effect::ClientEffect::Navigate {
        path: "https://docs.test/a".into(),
        params: None,
        options: Some(orbital_core_base::client_effect::NavigateOptions { crumb: None, replace: None, external: Some(true) }),
    };
    let mut core = opened(routed_schema());
    go(&mut core, "/notes/42", None);
    let before = core.current_page.clone();
    core.execute_client_effect(external, "T");
    assert!(core.pending_external_opens.is_empty(), "the port, not the effect's option, says what leaves the app");
    core.run_blocking();
    assert_eq!(core.pending_external_opens, vec!["https://docs.test/a".to_string()]);
    assert_eq!(core.current_page, before, "the app page is unchanged");
}

#[test]
fn control_an_app_navigate_opens_nothing_outside() {
    let mut core = opened(routed_schema());
    go(&mut core, "/notes", None);
    assert!(core.pending_external_opens.is_empty());
}

/// Two orbitals, each with one trait; the same trait name in both makes the program surface ambiguous.
fn two_trait_schema(first: &str, second: &str) -> OrbitalSchema {
    let orbital = |name: &str, entity: &str, trait_name: &str| {
        serde_json::json!({
            "name": name,
            "entity": { "name": entity, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": trait_name,
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                }
            }]
        })
    };
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [orbital("Left", "Note", first), orbital("Right", "Card", second)]
    }))
    .unwrap()
}

#[test]
fn a_refused_program_surface_fails_the_report_by_name() {
    let mut core = ClientCore::new(two_trait_schema("Gate", "Gate"), None, crate::support::SCHEDULER);
    assert!(core.kernel().is_some(), "the kernel takes the program");
    core.report_presence(&[("Gate", false)]);
    core.run_blocking();
    let (message, error) = core.status_message.clone().expect("a status");
    assert!(error && message.contains("ambiguous trait Gate"), "{message}");
}

#[test]
fn control_an_answered_program_surface_takes_the_report() {
    let mut core = ClientCore::new(two_trait_schema("Gate", "Lock"), None, crate::support::SCHEDULER);
    core.report_presence(&[("Gate", false)]);
    core.run_blocking();
    assert_eq!(core.status_message, None);
    assert_eq!(core.shown_reported.len(), 1, "the trait with no box was absent already");
}

#[test]
fn process_response_holds_the_kernels_rows_not_copies() {
    let mut raw = serde_json::to_value(client_render_ui_schema()).unwrap();
    raw["orbitals"][0]["entity"]["persistence"] = serde_json::json!("runtime");
    let mut core = ClientCore::new(from_json_value(&raw).unwrap(), None, crate::support::SCHEDULER);
    let row = from_json_value(&serde_json::json!({ "id": "n1" })).unwrap();
    core.kernel().unwrap().seed("Note", vec![row]).unwrap();
    core.process_response("SHOW", None, EventResponse { success: true, ..Default::default() });
    let held = core.kernel().unwrap().held_rows("Note").unwrap();
    assert!(Arc::ptr_eq(&core.entities["Note"][0], &held[0]));
}

#[test]
fn control_a_responses_rows_the_kernel_does_not_hold_are_cached() {
    let mut core = ClientCore::new(client_render_ui_schema(), None, crate::support::SCHEDULER);
    let row: Value = from_json_value(&serde_json::json!({ "id": "t1" })).unwrap();
    let data = [("Task".to_string(), vec![row.clone()])].into_iter().collect();
    core.process_response("SHOW", None, EventResponse { success: true, data: Some(data), ..Default::default() });
    assert_eq!(core.entities["Task"].len(), 1);
    assert_eq!(*core.entities["Task"][0], row);
}

#[test]
fn a_controls_payload_id_addresses_no_row() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.init_all_traits_blocking();
    let payload = from_json_str("{\"id\":\"r1\",\"row\":{\"id\":\"r1\"},\"data\":{\"id\":\"r1\"}}").unwrap();
    core.dispatch_control("CLICK", Some("Second"), payload);
    assert_eq!(core.kernel().unwrap().snapshot_trait("Second", None).state, "clicked");
}

#[test]
fn control_a_controls_payload_entity_id_addresses_its_row() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.init_all_traits_blocking();
    core.dispatch_control("CLICK", Some("Second"), from_json_str("{\"entityId\":\"r1\"}").unwrap());
    let kernel = core.kernel().unwrap();
    assert_eq!(kernel.snapshot_trait("Second", Some("r1")).state, "clicked");
    assert_eq!(kernel.snapshot_trait("Second", None).state, "idle");
}

#[test]
fn a_sourceless_control_with_no_active_trait_is_refused_not_sent_to_a_made_up_one() {
    let mut value = serde_json::to_value(peer_buttons_schema()).unwrap();
    value["orbitals"][0]["traits"] = serde_json::json!([]);
    let mut core = ClientCore::new(from_json_value(&value).unwrap(), None, crate::support::SCHEDULER);
    assert_eq!(core.current_trait_name, "");
    assert_eq!(core.post_control("CLICK", None, Value::Null), None);
    assert_eq!(core.status_message, Some(("Error: CLICK: no trait is active to dispatch it to".to_string(), true)));
}

#[test]
fn control_a_control_with_a_source_is_posted() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    assert!(core.post_control("CLICK", Some("First"), Value::Null).is_some());
}

/// Page `/host` lists `Host`, which embeds `Child`; page `/child` lists `Child` itself.
fn embedded_elsewhere_schema() -> OrbitalSchema {
    let shows = |name: &str, effect: serde_json::Value| {
        serde_json::json!({ "name": name, "dispatch": "client", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [effect] }] } })
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                shows("Host", serde_json::json!(["render-ui", "main", "@trait.Child"])),
                shows("Child", serde_json::json!(["render-ui", "main", { "type": "page-header", "title": "child" }]))
            ],
            "pages": [
                { "name": "HostPage", "path": "/host", "traits": [{ "ref": "Host" }] },
                { "name": "ChildPage", "path": "/child", "traits": [{ "ref": "Child" }] }
            ]
        }]
    })))
    .unwrap()
}

#[test]
fn a_trait_embedded_on_another_page_writes_main_on_the_page_that_lists_it() {
    let mut core = opened(embedded_elsewhere_schema());
    go(&mut core, "/child", None);
    assert_eq!(main_titles(&core), ["child"]);
}

#[test]
fn control_a_trait_the_open_page_embeds_never_writes_main() {
    let mut core = opened(embedded_elsewhere_schema());
    go(&mut core, "/host", None);
    let sources: Vec<_> = core.page_main_contents().into_iter().filter_map(|c| c.source_trait).collect();
    assert_eq!(sources, ["Host"]);
    assert!(core.is_embedded("Child"));
}

#[test]
fn a_failure_with_no_text_carries_the_kernels_rejection_code() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    let response = from_json_value(&serde_json::json!({ "success": false, "rejections": [{ "code": "no-dispatchable-traits" }] })).unwrap();
    core.process_response("CLICK", None, response);
    assert_eq!(core.status_message, Some(("no-dispatchable-traits".to_string(), true)));
}

#[test]
fn control_a_failure_with_text_carries_the_text() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.process_response("CLICK", None, EventResponse::error("refused here"));
    assert_eq!(core.status_message, Some(("refused here".to_string(), true)));
}

#[test]
fn a_repaint_failure_with_no_text_carries_the_kernels_code() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.process_response("CLICK", None, init_response(serde_json::json!([{ "code": "repaint-failed", "slot": "main" }])));
    assert_eq!(core.slot_faults.get("main").map(String::as_str), Some("repaint-failed"));
}

#[test]
fn control_a_repaint_failure_with_text_carries_the_text() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.process_response("CLICK", None, init_response(serde_json::json!([{ "code": "repaint-failed", "slot": "main", "error": "boom" }])));
    assert_eq!(core.slot_faults.get("main").map(String::as_str), Some("boom"));
}

#[test]
fn a_pageless_program_knows_its_embedded_traits_after_start() {
    let mut core = opened(peer_main_schema());
    assert!(core.is_embedded("Child"), "the start answer names the embedded traits");
    core.drive_blocking("SHOW_CHILD", Some("Child"), Value::Null);
    assert!(main_titles(&core).is_empty(), "an embedded trait does not write main");
    assert!(core.trait_content.contains_key("Child"));
}

#[test]
fn control_a_pageless_program_that_embeds_nothing_names_none_at_start() {
    let core = opened(client_render_ui_schema());
    assert!(!core.is_embedded("RenderTrait"));
}

fn unapplied_frame(notice: Option<crate::client::client_kernel::FailedNotice>) -> ClientOut {
    ClientOut::Failed {
        input: 0,
        orbital: None,
        trait_name: None,
        event: None,
        message: "offline".to_string(),
        cause: None,
        notice,
        item: Some(crate::client::client_kernel::FeedFolded::Dispatch { orbital: "Main".into(), trait_name: None, event: "X".into(), payload: None }),
    }
}

#[test]
fn an_unanswered_live_frame_states_the_notice() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.fold(unapplied_frame(Some(crate::client::client_kernel::FailedNotice { message_key: "error.noAnswer" })), 0);
    assert!(core.notice.is_some());
}

#[test]
fn control_a_frame_refused_for_another_reason_states_none() {
    let mut core = ClientCore::new(peer_buttons_schema(), None, crate::support::SCHEDULER);
    core.fold(unapplied_frame(None), 0);
    assert!(core.notice.is_none());
}
