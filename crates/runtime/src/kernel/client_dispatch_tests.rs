use orbital_core_base::json_value::from_json_value;
use super::*;
use crate::entity_source::InMemoryEntityCache;
use crate::server_leg::ServerLegCollector;
use {
    orbital_core_base::bus_event::{BusEventSource, EmittedEvent},
    orbital_core_base::client_effect::ClientEffect,
};

/// `Persistor` (PersistedAwaited: no declared `dispatch`)
/// transitions `idle -[CREATE]-> created` via a real `persist` effect —
/// the server-only effect that must reach the `ServerLegCollector`.
fn persisted_awaited_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Persistor",
                "linkedEntity": "Note",
                "stateMachine": {
                    "states": [
                        { "name": "idle", "isInitial": true },
                        { "name": "created" }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        {
                            "from": "idle", "to": "created", "event": "CREATE",
                            "effects": [
                                ["set", "@entity.title", "Hello"],
                                ["persist", "create", "Note", {}]
                            ]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

/// `LocalToggle` declares `dispatch: "client"` but STILL carries a
/// `persist` effect — a schema no validator should ever let through
/// (`[client]` is only legal where nothing needs the server),
/// reproduced here deliberately to prove the kernel's
/// defensive drop holds even when the collector has something to drain.
fn hybrid_with_stray_persist_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "LocalToggle",
                "linkedEntity": "Note",
                "dispatch": "client",
                "stateMachine": {
                    "states": [
                        { "name": "idle", "isInitial": true },
                        { "name": "created" }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        {
                            "from": "idle", "to": "created", "event": "CREATE",
                            "effects": [["persist", "create", "Note", {}]]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

/// `RenderTrait` has NO linked entity, but its `SHOW` transition renders
/// `@payload.title` into `main` — proves render-ui resolves live in a
/// Client-env kernel (native shells depend on this).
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
                            "effects": [["render-ui", "main", { "title": "@payload.title" }]]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

/// A listener trait, used by the `apply_server_response` tests: fires
/// `LISTENED` when a server-emitted `PING` (source `Emitter`) is folded.
fn server_response_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Emitter",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                    }
                },
                {
                    "name": "Listener",
                    "linkedEntity": "Note",
                    "listens": [{
                        "event": "PING", "triggers": "PONG",
                        "source": { "kind": "trait", "trait": "Emitter" }
                    }],
                    "stateMachine": {
                        "states": [
                            { "name": "idle", "isInitial": true },
                            { "name": "ponged" }
                        ],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "ponged", "event": "PONG" }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn client_kernel_with(schema: OrbitalSchema) -> (Arc<RuntimeKernel>, Arc<ServerLegCollector>) {
    let collector = Arc::new(ServerLegCollector::new());
    let config = KernelConfig {
        environment: RuntimeEnvironment::Client,
        delegate: Some(collector.clone() as Arc<dyn crate::effects::executor::EffectDelegate>),
        ..KernelConfig::new(crate::support::SCHEDULER)
    };
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        config,
    );
    kernel.register_schema(schema).unwrap();
    (kernel, collector)
}

fn server_kernel_with(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

#[test]
fn client_env_a_client_step_with_delegated_server_work_posts_that_step_as_its_leg() {
    let (kernel, _collector) = client_kernel_with(hybrid_with_stray_persist_schema());
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "LocalToggle", None, "CREATE", Value::Null, None)
        .unwrap();
    assert_eq!(dispatch.mode, DispatchMode::HybridClientOnly);
    assert_eq!(leg_shapes(&dispatch.server_legs), vec![("CREATE".to_string(), Some("LocalToggle".to_string()), Some("LocalToggle".to_string()))]);
}

#[test]
fn control_client_env_a_client_step_with_no_server_work_posts_no_leg() {
    let (kernel, _collector) = client_kernel_with(hybrid_with_stray_persist_schema());
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "LocalToggle", None, "INIT", Value::Null, None)
        .unwrap();
    assert_eq!(dispatch.mode, DispatchMode::HybridClientOnly);
    assert!(dispatch.server_legs.is_empty(), "{:?}", dispatch.server_legs);
}

#[test]
fn client_env_delegates_persist_and_collects_server_leg() {
    let (kernel, _collector) = client_kernel_with(persisted_awaited_schema());
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Persistor", None, "CREATE", Value::Null, None)
        .unwrap();
    assert_eq!(dispatch.mode, DispatchMode::PersistedAwaited);
    assert_eq!(dispatch.server_legs.len(), 1);
    let leg = dispatch.server_legs[0].clone();
    assert_eq!(leg.event, "CREATE");
    assert_eq!(leg.target_trait.as_deref(), Some("Persistor"));
    assert_eq!(leg.source_trait.as_deref(), Some("Persistor"));
    assert!(leg.traits.is_none(), "the browser ran nothing, so no steps are carried");
    // No row before CREATE: the server replays from its own, nothing carried.
    assert!(leg.entity_by_trait.is_none());
}

#[test]
fn a_cascade_leg_is_addressed_to_the_listener_from_its_emitter() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Composer", "dispatch": "client", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "SEND", "effects": [["emit", "SAVE", {}]] }] } },
                { "name": "Persistor", "linkedEntity": "Note",
                  "listens": [{ "event": "SAVE", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Composer" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "DO_CREATE", "effects": [["persist", "create", "Note", {}]] }] } }
            ]
        }]
    })))
    .unwrap();
    let (kernel, _collector) = client_kernel_with(schema);
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Composer", None, "SEND", Value::Null, None)
        .unwrap();
    let leg = dispatch
        .server_legs
        .first()
        .expect("the persistor's write owes a leg");
    assert_eq!(leg.target_trait.as_deref(), Some("Persistor"));
    assert_eq!(leg.event, "DO_CREATE");
    assert_eq!(leg.source_trait.as_deref(), Some("Composer"));
    assert!(leg.traits.is_none(), "no step list rides the leg");
    assert_eq!(dispatch.server_legs.len(), 1, "the client emitter's own step posts nothing");
}

#[test]
fn a_posted_dispatch_awaits_no_trait_because_the_browser_steps_only_client_traits() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Composer", "dispatch": "client", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "SEND", "effects": [["emit", "SAVE", {}]] }] } },
                { "name": "Persistor", "linkedEntity": "Note",
                  "listens": [{ "event": "SAVE", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Composer" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }],
                    "transitions": [{ "from": "idle", "to": "saved", "event": "DO_CREATE", "effects": [["persist", "create", "Note", {}]] }] } }
            ]
        }]
    })))
    .unwrap();
    let (kernel, _collector) = client_kernel_with(schema);
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Composer", None, "SEND", Value::Null, None)
        .unwrap();
    assert_eq!(leg_shapes(&dispatch.server_legs).len(), 1, "the Persistor's delivery is posted");
    assert!(dispatch.awaiting.is_empty(), "the browser stepped no server trait, so none awaits: {:?}", dispatch.awaiting);
}

#[test]
fn control_a_local_dispatch_with_no_leg_awaits_nothing() {
    let (kernel, _collector) = client_kernel_with(hybrid_with_stray_persist_schema());
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "LocalToggle", None, "CREATE", Value::Null, None)
        .unwrap();
    assert!(dispatch.awaiting.is_empty());
}

#[test]
fn a_posted_server_step_carries_what_its_answer_will_draw() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Desk", "linkedEntity": "Note", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Note", { "emit": { "success": "GOT" } }]] },
                    { "from": "idle", "to": "idle", "event": "GOT",
                      "effects": [["render-ui", "main", { "type": "data-table", "title": "Notes", "items": "@payload.data" }]] }
                ] } }]
        }]
    })))
    .unwrap();
    let (kernel, _collector) = client_kernel_with(schema);
    kernel.program_turn().mount_traits(["Desk"]);
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("Main", "Desk", None, "INIT", Value::object(ValueMap::default()), Some("tab-1"))
        .unwrap();
    let awaiting = dispatch.stateful_leg.as_ref().map_or(&dispatch.awaiting, |leg| &leg.awaiting);
    let drawings: Vec<_> = awaiting.iter().flat_map(|a| a.renders.iter())
        .map(|r| (r.slot.as_str(), serde_json::to_value(&r.drawing).unwrap()))
        .collect();
    assert_eq!(drawings, [("main", serde_json::json!({ "type": "data-table", "title": "Notes", "isLoading": true }))]);
}

#[test]
fn control_a_trait_entry_without_event_still_deserializes() {
    let entry: TraitFrom =
        from_json_value(&(serde_json::json!({ "trait": "A", "from": "idle" }))).unwrap();
    assert_eq!(entry.event, None);
    assert_eq!(
        serde_json::to_value(&entry).unwrap(),
        serde_json::json!({ "trait": "A", "from": "idle" })
    );
}

fn server_counter_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [{
                "name": "Counter",
                "linkedEntity": "Tally",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "bumped" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "bumped", "event": "BUMP", "effects": [["set", "@entity.n", 1]] }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

#[test]
fn a_server_traits_event_is_answered_with_frames_and_its_state_stays_on_the_server() {
    let kernel = server_kernel_with(server_counter_schema());
    let turn = kernel.program_turn();
    turn.dispatch("Counter", None, "INIT", Value::Null).unwrap();
    let outcomes = turn.dispatch("Counter", None, "BUMP", Value::Null).unwrap();
    let response = turn.response_for(&outcomes, "Counter", "BUMP");
    assert_eq!(turn.get_state("Counter", None).unwrap().current_state, "bumped");
    let delta = response.frames.expect("the server answers with the frames it wrote");
    let written = delta.ops.iter().any(|op| match op {
        crate::effects::FrameOp::Put { fields, .. } => fields.get("n") == Some(&Value::Number(1.0)),
        crate::effects::FrameOp::Set { frames } => frames.iter().any(|(_, fields)| fields.get("n") == Some(&Value::Number(1.0))),
        _ => false,
    });
    assert!(written, "the written field reaches the browser as a frame op");
}

#[test]
fn control_a_client_traits_leg_to_a_server_trait_is_still_posted() {
    let (kernel, _collector) = client_kernel_with(local_seed_downstream_persist_schema());
    let turn = kernel.program_turn();
    turn.dispatch_with_server_leg("App", "Composer", None, "DRAFT", Value::object(ValueMap::from_iter([("value".into(), Value::from("hi"))])), None).unwrap();
    let dispatch = turn.dispatch_with_server_leg("App", "Composer", None, "SEND", Value::Null, None).unwrap();
    assert_eq!(dispatch.mode, DispatchMode::HybridClientOnly);
    assert_eq!(dispatch.server_legs.len(), 1);
    assert_eq!(dispatch.server_legs[0].target_trait.as_deref(), Some("Persistor"));
}

#[test]
fn render_ui_runs_locally_in_client_env() {
    let (kernel, _collector) = client_kernel_with(render_ui_schema());
    let mut payload = ValueMap::default();
    payload.insert("title".into(), Value::string("Hello"));
    let outcomes = kernel.program_turn()
        .dispatch("RenderTrait", None, "SHOW", Value::object(payload))
        .unwrap();
    let response = EventResponse::from_process_results(&outcomes, "RenderTrait", "SHOW");
    let effects = response
        .client_effects();
    let render = effects
        .iter()
        .find(|e| matches!(e, ClientEffect::RenderUi { .. }))
        .expect("a render-ui client effect");
    let ClientEffect::RenderUi { config, .. } = render else {
        unreachable!()
    };
    let title = config
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|o| o.get("title"))
        .cloned();
    assert_eq!(
        title,
        Some(Value::string("Hello")),
        "the binding must be RESOLVED (not the literal '@payload.title' token), \
             even though this kernel is Client-env with no render handler configured"
    );
}

/// App-level `theme: "clay-light"`, no orbital-level override — the
/// `std-notes` shape the live `orb dev` gate checks. `ThemeTrait`'s `SHOW`
/// transition renders the bare sigil directly, same as an atom's
/// `data-theme: @currentTheme` binding (`std-app-layout.lolo`).
fn render_ui_theme_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "theme": "clay-light",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "ThemeTrait",
                "stateMachine": {
                    "states": [
                        { "name": "idle", "isInitial": true },
                        { "name": "shown" }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        {
                            "from": "idle", "to": "shown", "event": "SHOW",
                            "effects": [["render-ui", "main", { "data-theme": "@currentTheme" }]]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

#[test]
fn current_theme_binding_resolves_in_render_ui() {
    let kernel = server_kernel_with(render_ui_theme_schema());
    let outcomes = kernel.program_turn()
        .dispatch("ThemeTrait", None, "SHOW", Value::Null)
        .unwrap();
    let response = EventResponse::from_process_results(&outcomes, "ThemeTrait", "SHOW");
    let effects = response
        .client_effects();
    let render = effects
        .iter()
        .find(|e| matches!(e, ClientEffect::RenderUi { .. }))
        .expect("a render-ui client effect");
    let ClientEffect::RenderUi { config, .. } = render else {
        unreachable!()
    };
    let theme = config
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|o| o.get("data-theme"))
        .cloned();
    assert_eq!(
        theme,
        Some(Value::string("clay-light")),
        "the @currentTheme sigil must resolve to the declared app-level theme key, \
             not round-trip as the literal '@currentTheme' token"
    );
}

fn pages_schema(extra_shell_pages: serde_json::Value) -> OrbitalSchema {
    let mut shell_pages = vec![
        serde_json::json!({ "name": "HomePage", "path": "/", "traits": [{ "ref": "Layout" }] }),
        serde_json::json!({ "name": "DetailPage", "path": "/items/:id", "label": "Detail", "traits": [] }),
    ];
    shell_pages.extend(extra_shell_pages.as_array().cloned().unwrap_or_default());
    from_json_value(&(serde_json::json!({
        "name": "SigilApp",
        "typeContractVersion": 1, "orbitals": [
            {
                "name": "ShellOrbital",
                "entity": { "name": "Shell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Layout",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                            "effects": [["render-ui", "main", { "type": "stack", "items": "@pages" }]] }]
                    }
                }],
                "pages": shell_pages
            },
            {
                "name": "ItemsOrbital",
                "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [],
                "pages": [
                    { "name": "ItemsPage", "path": "/items", "label": "Items", "icon": "list", "roles": ["admin", "staff"], "traits": [] },
                    { "name": "DuplicatePage", "path": "/items", "label": "Items again", "traits": [] }
                ]
            }
        ]
    })))
    .unwrap()
}

fn rendered_items(schema: OrbitalSchema) -> Option<Value> {
    let kernel = server_kernel_with(schema);
    let outcomes = kernel.program_turn()
        .dispatch("Layout", None, "INIT", Value::Null)
        .unwrap();
    let response = EventResponse::from_process_results(&outcomes, "Layout", "INIT");
    response.client_effects().into_iter().find_map(|e| match e {
        ClientEffect::RenderUi { config, .. } => config
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get("items"))
            .cloned(),
        _ => None,
    })
}

#[test]
fn pages_binding_resolves_to_the_app_wide_root_nav_entries() {
    let items = rendered_items(pages_schema(serde_json::json!([])));
    let expected: Value = from_json_value(&(serde_json::json!([
        { "href": "/items", "label": "Items", "icon": "list", "roles": ["admin", "staff"] }
    ])))
    .unwrap();
    assert_eq!(items, Some(expected));
}

#[test]
fn pages_binding_lists_entries_in_orbital_order_without_duplicates_params_or_unlabeled_pages() {
    let items = rendered_items(pages_schema(serde_json::json!([
        { "name": "AboutPage", "path": "/about", "label": "About", "traits": [] }
    ])));
    let hrefs: Vec<String> = items
        .as_ref()
        .and_then(Value::as_boxed_list)
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    e.get_path("href").as_deref()
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(hrefs, ["/about", "/items"]);
}

#[test]
fn a_second_registered_program_adds_its_entries_after_the_first_and_skips_a_listed_path() {
    let kernel = server_kernel_with(pages_schema(serde_json::json!([])));
    let second: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "Second",
        "typeContractVersion": 1, "orbitals": [{
            "name": "ExtraOrbital",
            "entity": { "name": "Extra", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [],
            "pages": [
                { "name": "Again", "path": "/items", "label": "Again", "traits": [] },
                { "name": "Zeta", "path": "/zeta", "label": "Zeta", "traits": [] }
            ]
        }]
    })))
    .unwrap();
    kernel.register_schema(second).unwrap();
    let outcomes = kernel.program_turn()
        .dispatch("Layout", None, "INIT", Value::Null)
        .unwrap();
    let response = EventResponse::from_process_results(&outcomes, "Layout", "INIT");
    let hrefs: Vec<String> = response
        .client_effects()
        .into_iter()
        .find_map(|e| match e {
            ClientEffect::RenderUi { config, .. } => config
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|o| o.get("items"))
                .and_then(Value::as_boxed_list)
                .map(|a| {
                    a.iter()
                        .filter_map(|i| {
                            i.get_path("href").as_deref()
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect()
                }),
            _ => None,
        })
        .unwrap();
    assert_eq!(hrefs, ["/items", "/zeta"]);
}

#[test]
fn control_a_program_with_no_labeled_root_page_has_no_entries() {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "NoNav",
        "typeContractVersion": 1, "orbitals": [{
            "name": "ShellOrbital",
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Layout",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", { "type": "stack", "items": "@pages" }]] }]
                }
            }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [] }]
        }]
    })))
    .unwrap();
    assert_eq!(rendered_items(schema), Some(Value::array(Vec::new())));
}

fn i18n_schema(locales: bool) -> OrbitalSchema {
    let mut schema = serde_json::json!({
        "name": "Site",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "HomeView", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "HomePage",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{
                        "from": "idle", "to": "idle", "event": "SHOW",
                        "effects": [["render-ui", "main", {
                            "title": ["i18n/t", "site:hero.title"],
                            "count": ["i18n/t", "site:posts.count", { "n": 3 }],
                            "className": ["if", ["==", ["i18n/t", "site:cta"], ""], "hidden", ""],
                            "lang": "@locale",
                            "titleAr": ["i18n/t", "site:hero.title", { "locale": "ar" }],
                            "dirAr": ["i18n/direction", { "locale": "ar" }]
                        }]]
                    }]
                }
            }]
        }]
    });
    if locales {
        schema["locales"] = serde_json::json!(["en", "ar"]);
        schema["messages"] = serde_json::json!({
            "en": { "site:hero.title": "Hello", "site:posts.count": "{{n}} posts", "site:cta": "Start" },
            "ar": { "site:hero.title": "مرحبا", "site:posts.count": "{{n}} منشورات", "site:cta": "ابدأ" }
        });
    }
    from_json_value(&schema).unwrap()
}

fn field(config: &Value, key: &str) -> Value {
    config
        .as_object()
        .and_then(|o| o.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

fn rendered_config(turn: &crate::kernel::Turn<'_>) -> Value {
    let outcomes = turn
        .dispatch("HomePage", None, "SHOW", Value::Null)
        .unwrap();
    let response = EventResponse::from_process_results(&outcomes, "HomePage", "SHOW");
    let effects = response.client_effects();
    let Some(ClientEffect::RenderUi { config, .. }) = effects
        .iter()
        .find(|e| matches!(e, ClientEffect::RenderUi { .. }))
    else {
        panic!("no render-ui effect");
    };
    config.clone().unwrap_or(Value::Null)
}

#[test]
fn i18n_t_renders_the_dispatch_viewers_locale() {
    let kernel = server_kernel_with(i18n_schema(true));
    let turn = kernel.program_turn();
    let _locale = turn.enter_locale(Some("ar")).unwrap();
    let config = rendered_config(&turn);
    assert_eq!(field(&config, "title"), Value::string("مرحبا"));
    assert_eq!(field(&config, "count"), Value::string("3 منشورات"));
    assert_eq!(field(&config, "className"), Value::string(""));
    assert_eq!(field(&config, "lang"), Value::string("ar"));
}

#[test]
fn i18n_t_with_a_locale_reads_that_catalog_under_another_viewer_locale() {
    let kernel = server_kernel_with(i18n_schema(true));
    let turn = kernel.program_turn();
    let _locale = turn.enter_locale(Some("en")).unwrap();
    let config = rendered_config(&turn);
    assert_eq!(field(&config, "title"), Value::string("Hello"), "control: no locale reads the active catalog");
    assert_eq!(field(&config, "titleAr"), Value::string("مرحبا"));
    assert_eq!(field(&config, "dirAr"), Value::string("rtl"));
}

#[test]
fn control_i18n_t_without_a_viewer_locale_renders_the_first_declared() {
    let kernel = server_kernel_with(i18n_schema(true));
    let config = rendered_config(&kernel.program_turn());
    assert_eq!(field(&config, "title"), Value::string("Hello"));
    assert_eq!(field(&config, "lang"), Value::string("en"));
}

#[test]
fn edge_a_locale_the_program_does_not_declare_is_refused() {
    let kernel = server_kernel_with(i18n_schema(true));
    let err = kernel
        .program_turn()
        .enter_locale(Some("fr"))
        .err()
        .expect("undeclared locale");
    assert!(err.to_string().contains("\"fr\""), "{err}");
}

#[test]
fn the_viewer_locale_paints_a_dispatch_that_names_none() {
    let kernel = server_kernel_with(i18n_schema(true));
    kernel.set_viewer_locale(Some("ar".into())).unwrap();
    let config = rendered_config(&kernel.program_turn());
    assert_eq!(field(&config, "title"), Value::string("مرحبا"));
    assert_eq!(field(&config, "lang"), Value::string("ar"));
    let turn = kernel.program_turn();
    let _locale = turn.enter_locale(Some("en")).unwrap();
    assert_eq!(field(&rendered_config(&turn), "title"), Value::string("Hello"), "a dispatch's own locale wins");
}

#[test]
fn the_effective_locale_reads_what_the_viewer_set_else_the_first_declared() {
    let kernel = server_kernel_with(i18n_schema(true));
    assert_eq!(kernel.program_turn().effective_locale().as_deref(), Some("en"), "control: unset answers the first declared");
    kernel.set_viewer_locale(Some("ar".into())).unwrap();
    assert_eq!(kernel.program_turn().effective_locale().as_deref(), Some("ar"));
    let turn = kernel.program_turn();
    let _locale = turn.enter_locale(Some("en")).unwrap();
    assert_eq!(turn.effective_locale().as_deref(), Some("en"), "a dispatch's own locale wins, as for i18n/t");
}

#[test]
fn edge_an_undeclared_viewer_locale_is_refused() {
    let kernel = server_kernel_with(i18n_schema(true));
    assert!(kernel.set_viewer_locale(Some("fr".into())).is_err());
    assert_eq!(field(&rendered_config(&kernel.program_turn()), "lang"), Value::string("en"), "control: the refused locale is not kept");
}

#[test]
fn edge_a_program_without_locales_accepts_any_viewer_locale() {
    let kernel = server_kernel_with(i18n_schema(false));
    assert!(kernel.program_turn().enter_locale(Some("en")).is_ok());
}

/// `Note` is persistent and bound to the store driver `Rows`, an orbital the browser never runs (EXEC-STORE-4).
fn store_bound_response_schema() -> OrbitalSchema {
    let mut schema = serde_json::to_value(server_response_schema()).unwrap();
    schema["orbitals"][0]["entity"]["persistence"] = serde_json::json!("persistent");
    schema["orbitals"][0]["entity"]["store"] = serde_json::json!("Rows");
    schema["orbitals"][0]["entity"]["read_policy"] = serde_json::json!(true); schema["orbitals"][0]["entity"]["create_policy"] = serde_json::json!(true); schema["orbitals"][0]["entity"]["update_policy"] = serde_json::json!(true); schema["orbitals"][0]["entity"]["delete_policy"] = serde_json::json!(true);
    schema["orbitals"].as_array_mut().unwrap().push(serde_json::json!({
        "name": "Rows",
        "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun",
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [] } }]
    }));
    from_json_value(&schema).unwrap()
}

fn note_response() -> EventResponse {
    let mut row = ValueMap::default();
    row.insert("id".into(), Value::string("n-1"));
    let mut data = HashMap::new();
    data.insert("Note".to_string(), vec![Value::object(row)]);
    EventResponse { success: true, transitioned: true, data: Some(data), ..Default::default() }
}

#[test]
fn a_client_kernel_keeps_the_rows_the_server_sent_for_a_store_bound_entity() {
    let (kernel, _) = client_kernel_with(store_bound_response_schema());
    kernel.program_turn().apply_server_response(&note_response(), &HashSet::new()).unwrap();
    assert!(kernel.entity_source().read("Note", "n-1").unwrap().is_object());
}

#[test]
fn control_a_server_kernel_answers_a_store_bound_entity_only_through_its_driver() {
    let kernel = server_kernel_with(store_bound_response_schema());
    let refused = kernel.program_turn().apply_server_response(&note_response(), &HashSet::new()).unwrap_err();
    assert!(refused.to_string().contains("answered only on the resumable path"), "{refused}");
}

#[test]
fn apply_server_response_merges_data_and_states() {
    let kernel = server_kernel_with(server_response_schema());
    let mut row = ValueMap::default();
    row.insert("id".into(), Value::string("n-1"));
    row.insert(
        "title".into(),
        Value::string("From server"),
    );
    let mut data = HashMap::new();
    data.insert("Note".to_string(), vec![Value::object(row)]);

    let mut listener_entity = ValueMap::default();
    listener_entity.insert("id".into(), Value::string("singleton"));
    listener_entity.insert("note".into(), Value::string("n-1"));
    let frames = crate::effects::FrameDelta::absolute([("Listener".to_string(), listener_entity)]);

    let mut states = HashMap::new();
    states.insert("Listener".to_string(), "ponged".to_string());

    let response = EventResponse {
        success: true,
        transitioned: true,
        states,
        emitted_events: Vec::new(),
        data: Some(data),
        frames: Some(frames),
        ..Default::default()
    };

    kernel.program_turn()
        .apply_server_response(&response, &HashSet::new())
        .unwrap();

    let note = kernel.entity_source().read("Note", "n-1").unwrap();
    assert_eq!(
        note.as_object().unwrap().get("title"),
        Some(&Value::string("From server"))
    );
    let listener_frame = kernel.program_turn().snapshot_trait("Listener", None).entity;
    assert_eq!(
        listener_frame.as_object().unwrap().get("note"),
        Some(&Value::string("n-1"))
    );
    assert_eq!(
        kernel.program_turn()
            .get_state("Listener", None)
            .unwrap()
            .current_state,
        "ponged"
    );
}

/// A server trait `Emitter` whose `SHOW` a browser-run `Shown` hears, writing each payload's `id` onto its frame in order.
fn repeated_emit_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }] },
            "traits": [
                {
                    "name": "Emitter",
                    "linkedEntity": "View",
                    "emits": [{ "event": "SHOW", "scope": "external", "payloadSchema": [{ "name": "id", "type": "string", "required": true }] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                    }
                },
                {
                    "name": "Shown",
                    "linkedEntity": "View",
                    "dispatch": "client",
                    "listens": [{ "event": "SHOW", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Emitter" } }],
                    "stateMachine": {
                        "states": [{ "name": "ready", "isInitial": true }],
                        "events": [{ "key": "SHOW", "name": "Show", "payloadSchema": [{ "name": "id", "type": "string", "required": true }] }],
                        "transitions": [
                            { "from": "ready", "to": "ready", "event": "INIT" },
                            { "from": "ready", "to": "ready", "event": "SHOW", "effects": [["set", "@entity.seen", ["str/concat", "@entity.seen", "@payload.id"]]] }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn show_emitted(id: &str) -> EmittedEvent {
    let mut payload = ValueMap::default();
    payload.insert("id".into(), Value::string(id));
    EmittedEvent { external: None,
        event: "SHOW".to_string(),
        payload: Some(Value::object(payload)),
        source: Some(BusEventSource { orbital: Some("Main".to_string()), ..BusEventSource::from_trait("Emitter") }),
    }
}

/// One server step can emit the same event twice with different payloads (a page that first hides everything while it
/// loads, then shows what the read found): the browser folds both, in order, into the listener it runs (EXEC-DIST-10).
#[test]
fn a_server_reply_with_one_event_emitted_twice_folds_both_into_a_browser_listener_in_order() {
    let (kernel, _) = client_kernel_with(repeated_emit_schema());
    kernel.program_turn().dispatch("Shown", None, "INIT", Value::Null).unwrap();
    let response = EventResponse { success: true, transitioned: true, emitted_events: vec![show_emitted("a"), show_emitted("b")], ..Default::default() };
    kernel.program_turn().apply_server_response(&response, &HashSet::new()).unwrap();
    let frame = kernel.program_turn().snapshot_trait("Shown", None).entity;
    assert_eq!(frame.as_object().unwrap().get("seen"), Some(&Value::string("ab")), "the second SHOW was dropped or ran out of order");
}

#[test]
fn control_a_server_reply_with_one_emit_folds_it_once() {
    let (kernel, _) = client_kernel_with(repeated_emit_schema());
    kernel.program_turn().dispatch("Shown", None, "INIT", Value::Null).unwrap();
    let response = EventResponse { success: true, transitioned: true, emitted_events: vec![show_emitted("a")], ..Default::default() };
    kernel.program_turn().apply_server_response(&response, &HashSet::new()).unwrap();
    let frame = kernel.program_turn().snapshot_trait("Shown", None).entity;
    assert_eq!(frame.as_object().unwrap().get("seen"), Some(&Value::string("a")));
}

#[test]
fn apply_server_response_dedupes_locally_delivered_echo() {
    let kernel = server_kernel_with(server_response_schema());
    let response = EventResponse {
        success: true,
        transitioned: true,
        states: HashMap::new(),
        emitted_events: vec![EmittedEvent { external: None,
            event: "PING".to_string(),
            payload: None,
            source: Some(BusEventSource {
                orbital: Some("Main".to_string()),
                ..BusEventSource::from_trait("Emitter")
            }),
        }],
        ..Default::default()
    };

    // Already delivered locally — must NOT re-fire the listener.
    let mut already_delivered = HashSet::new();
    already_delivered.insert(("Emitter".to_string(), "PING".to_string()));
    let outcomes = kernel.program_turn()
        .apply_server_response(&response, &already_delivered)
        .unwrap();
    assert!(
        !outcomes.iter().any(|(t, _)| t == "Listener"),
        "an echo of a locally-delivered event must not re-run its listener"
    );

    // Nothing delivered locally — the listener must fire.
    let outcomes = kernel.program_turn()
        .apply_server_response(&response, &HashSet::new())
        .unwrap();
    assert!(
        outcomes
            .iter()
            .any(|(t, r)| t == "Listener" && r.new_state == "ponged"),
        "an event not already delivered must still cascade through the local listener"
    );
}

#[test]
fn already_delivered_from_includes_local_emits_and_seed() {
    let mut result = ProcessEventResult {
        ran_as: Default::default(),
        step: 0,
        cost: None,
        notices: Vec::new(),
        event: None,
        executed: true,
        previous_state: "idle".to_string(),
        new_state: "created".to_string(),
        effects_executed: 1,
        effect_results: vec![EffectResult::executed(Effect::Emit {
            event: "DRAFT_CREATED".to_string(),
            payload: Value::Null,
        })],
        entity_data: SharedEntity::null(),
        linked_entity: "Note".to_string(),
        payload: std::sync::Arc::new(Value::Null),
        entry: None,
        fired_arm: None,
        transition_index: None,
        entity_id: "singleton".into(),
        state_entity_id: "singleton".into(),
        guards: Vec::new(),
        effect_runs: Vec::new(),
        cascade_dropped: Vec::new(),
        cascade_cut: None,
        consumed_emits: Vec::new(),
        emit_source: orbital_core_base::bus_event::BusEventSource::from_trait("Persistor"),
        failure: None,
        written: SharedEntity::null(),
        callsite_payload: None,
        drew: None,
    };
    result.previous_state = "idle".to_string();
    let outcomes = vec![("Persistor".to_string(), result)];
    let response = EventResponse::from_process_results(&outcomes, "Persistor", "CREATE");
    let dispatch = ClientDispatch {
        response,
        server_legs: vec![EventRequest {
            event: "CREATE".to_string(),
            target_trait: Some("Persistor".to_string()),
            ..Default::default()
        }],
        outcomes,
        seed: ("Persistor".to_string(), "CREATE".to_string()),
        mode: DispatchMode::PersistedAwaited,
        awaiting: Vec::new(),
        stateful_leg: None,
    };

    let delivered = already_delivered_from(&dispatch);
    assert!(delivered.contains(&("Persistor".to_string(), "DRAFT_CREATED".to_string())));
    assert!(delivered.contains(&("Persistor".to_string(), "CREATE".to_string())));
}

#[test]
fn kernel_concurrent_dispatch_and_apply_no_deadlock() {
    let kernel = Arc::new(server_kernel_with(server_response_schema()));
    kernel.program_turn()
        .dispatch("Emitter", None, "INIT", Value::Null)
        .unwrap();
    kernel.program_turn()
        .dispatch("Listener", None, "INIT", Value::Null)
        .unwrap();

    let dispatch_kernel = kernel.clone();
    let dispatcher = std::thread::spawn(move || {
        for _ in 0..200 {
            let _ = dispatch_kernel.program_turn().dispatch("Emitter", None, "PING", Value::Null);
        }
    });

    let apply_kernel = kernel.clone();
    let applier = std::thread::spawn(move || {
        for _ in 0..200 {
            let response = EventResponse {
                success: true,
                emitted_events: vec![EmittedEvent { external: None,
                    event: "PING".to_string(),
                    payload: None,
                    source: Some(BusEventSource::from_trait("Emitter")),
                }],
                ..Default::default()
            };
            let _ = apply_kernel.program_turn().apply_server_response(&response, &HashSet::new());
        }
    });

    dispatcher
        .join()
        .expect("dispatcher thread must not panic or deadlock");
    applier
        .join()
        .expect("applier thread must not panic or deadlock");
}

/// std-realtime-chat's shape: a `local` composer emits SAVE; a persistor
/// listening to it runs the server-bound `persist create`.
fn local_seed_downstream_persist_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Message", "fields": [
                { "name": "id", "type": "string" },
                { "name": "content", "type": "string" }
            ] },
            "traits": [
                {
                    "name": "Composer",
                    "linkedEntity": "Message",
                    "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "ready", "isInitial": true }],
                        "transitions": [
                            { "from": "ready", "to": "ready", "event": "DRAFT",
                              "effects": [["set", "@entity.content", "@payload.value"]] },
                            { "from": "ready", "to": "ready", "event": "SEND",
                              "effects": [["emit", "SAVE", { "content": "@entity.content" }]] }
                        ]
                    }
                },
                {
                    "name": "Persistor",
                    "linkedEntity": "Message",
                    "listens": [{ "event": "SAVE", "source": { "kind": "trait", "trait": "Composer" }, "triggers": "DO_CREATE" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "DO_CREATE",
                              "effects": [["persist", "create", "Message", { "content": "@payload.content" }]] }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

/// A `local` seed never needs the server for its OWN effects, but the
/// traits its cascade reached may; that work is posted, not dropped.
#[test]
fn client_env_local_seed_posts_its_cascade_server_work() {
    let (kernel, _collector) = client_kernel_with(local_seed_downstream_persist_schema());
    kernel.program_turn()
        .dispatch_with_server_leg(
            "App",
            "Composer",
            None,
            "DRAFT",
            Value::object(ValueMap::from_iter([("value".into(), Value::from("hi"))])),
            None,
        )
        .unwrap();
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Composer", None, "SEND", Value::Null, None)
        .unwrap();
    assert_eq!(dispatch.mode, DispatchMode::HybridClientOnly);
    assert_eq!(dispatch.server_legs.len(), 1);
    let leg = &dispatch.server_legs[0];
    assert_eq!(leg.event, "DO_CREATE");
    assert_eq!(leg.target_trait.as_deref(), Some("Persistor"));
}

/// A local `Ticker` whose `beat` tick emits BEAT; `Listener` hears it; `Persistor` hears it
/// and persists. `Ticker` renders on INIT and has `ownArm` (an own BEAT arm) when asked.
fn tick_emit_schema(own_arm: bool) -> OrbitalSchema {
    let mut ticker_transitions = vec![
        serde_json::json!(
            { "from": "running", "to": "running", "event": "INIT",
              "effects": [["render-ui", "main", { "type": "typography", "content": "tick" }]] }),
        serde_json::json!(
            { "from": "running", "to": "running", "event": "PUSH", "effects": [["emit", "BEAT", { "n": 1 }]] }),
    ];
    if own_arm {
        ticker_transitions.push(serde_json::json!(
            { "from": "running", "to": "running", "event": "BEAT", "effects": [] }));
    }
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [
                { "name": "id", "type": "string" },
                { "name": "beats", "type": "number" }
            ] },
            "traits": [
                {
                    "name": "Ticker", "linkedEntity": "Note", "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "running", "isInitial": true }],
                        "transitions": ticker_transitions
                    },
                    "ticks": [
                        { "name": "beat", "interval": 1000,
                          "effects": [["set", "@entity.beats", 1], ["emit", "BEAT", { "n": 1 }]] },
                        { "name": "quiet", "interval": 1000,
                          "effects": [["set", "@entity.beats", 2]] },
                        { "name": "saver", "interval": 1000,
                          "effects": [["persist", "create", "Note", { "beats": 3 }]] },
                        { "name": "never", "interval": 1000,
                          "guard": ["=", 1, 2],
                          "effects": [["emit", "BEAT", {}]] }
                    ]
                },
                {
                    "name": "Listener", "linkedEntity": "Note", "dispatch": "client",
                    "listens": [{ "event": "BEAT", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Ticker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                        "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "effects": [] }]
                    }
                },
                {
                    "name": "Persistor", "linkedEntity": "Note",
                    "listens": [{ "event": "BEAT", "triggers": "DO_CREATE", "source": { "kind": "trait", "trait": "Ticker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "DO_CREATE",
                            "effects": [["persist", "create", "Note", { "beats": "@payload.n" }]] }]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn booted_ticker(own_arm: bool) -> (Arc<RuntimeKernel>, Arc<ServerLegCollector>) {
    let (kernel, collector) = client_kernel_with(tick_emit_schema(own_arm));
    kernel.program_turn()
        .dispatch_with_server_leg("App", "Ticker", None, "INIT", Value::Null, None)
        .unwrap();
    collector.drain();
    (kernel, collector)
}

#[test]
fn a_tick_emit_reaches_its_listener_through_the_cascade() {
    let (kernel, _collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "beat", Some("c1"))
        .unwrap();
    assert!(tick.outcome.executed);
    assert_eq!(tick.emits.len(), 1, "one emit, one cascade");
    let emit = &tick.emits[0].dispatch;
    assert_eq!(tick.emits[0].event, "BEAT");
    assert_eq!(
        tick.emits[0].payload,
        from_json_value(&serde_json::json!({ "n": 1 })).unwrap()
    );
    assert_eq!(
        emit.response.states.get("Listener").map(String::as_str),
        Some("heard")
    );
    assert!(emit.response.transitioned);
}

#[test]
fn the_emitter_is_not_re_seeded_by_its_own_tick_emit() {
    let (kernel, _collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "beat", None)
        .unwrap();
    let response = &tick.emits[0].dispatch.response;
    assert!(
        response.guard_failed.is_none(),
        "no guardFailed: {:?}",
        response.guard_failed
    );
    assert!(
        !response.states.contains_key("Ticker"),
        "the emitter is not an outcome of its own emit"
    );
    assert!(
        response
            .client_effects().is_empty(),
        "no repaint of the emitter's last render"
    );
}

#[test]
fn control_dispatching_the_emitted_event_as_a_seed_does_reseed_the_emitter() {
    let (kernel, _collector) = booted_ticker(false);
    let seeded = kernel.program_turn()
        .dispatch_with_server_leg("App", "Ticker", None, "BEAT", Value::Null, None)
        .unwrap();
    assert_eq!(
        seeded.response.guard_failed.as_deref(),
        Some("Ticker.BEAT"),
        "the old re-entry path reports the spurious guardFailed"
    );
    assert!(
        !seeded.response.client_effects().is_empty(),
        "and repaints the emitter"
    );
}

#[test]
fn an_emitter_with_its_own_arm_for_the_event_still_runs_it() {
    let (kernel, _collector) = booted_ticker(true);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "beat", None)
        .unwrap();
    let response = &tick.emits[0].dispatch.response;
    assert_eq!(
        response.states.get("Ticker").map(String::as_str),
        Some("running")
    );
    assert!(
        response.transitioned,
        "the same-trait cascade ran the own BEAT arm"
    );
}

#[test]
fn a_listener_s_persist_yields_a_tick_stamped_server_leg() {
    let (kernel, _collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "beat", Some("c1"))
        .unwrap();
    let emit = &tick.emits[0].dispatch;
    assert_eq!(emit.server_legs.len(), 1);
    let leg = &emit.server_legs[0];
    assert_eq!(leg.event, "DO_CREATE");
    assert_eq!(leg.tick.as_deref(), Some("beat"));
    assert_eq!(leg.target_trait.as_deref(), Some("Persistor"));
    assert_eq!(leg.client_id.as_deref(), Some("c1"));
    assert_eq!(emit.mode, DispatchMode::HybridClientOnly);
}

#[test]
fn control_a_dispatch_leg_carries_no_tick_stamp() {
    let (kernel, _collector) = booted_ticker(false);
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Ticker", None, "PUSH", Value::Null, None)
        .unwrap();
    let leg = dispatch
        .server_legs
        .first()
        .expect("same cascade, same leg");
    assert!(leg.tick.is_none());
}

#[test]
fn a_tick_without_an_emit_has_no_cascade_and_no_leg() {
    let (kernel, _collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "quiet", None)
        .unwrap();
    assert!(tick.outcome.executed);
    assert!(tick.emits.is_empty());
    assert_eq!(
        tick.discarded_server_effects, 0,
        "control: nothing server-bound"
    );
}

#[test]
fn a_ticks_own_server_effect_is_discarded_and_never_rides_the_next_leg() {
    let (kernel, collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "saver", None)
        .unwrap();
    assert!(tick.emits.is_empty(), "no event to replay it under");
    assert_eq!(tick.discarded_server_effects, 1, "counted, not silent");
    assert!(
        collector.drain().is_empty(),
        "the collector is clean afterwards"
    );
    let next = kernel.program_turn()
        .dispatch_with_server_leg("App", "Ticker", None, "PUSH", Value::Null, None)
        .unwrap();
    assert_eq!(
        next.server_legs.first().map(|leg| leg.event.as_str()),
        Some("DO_CREATE"),
        "the next dispatch's leg is its own"
    );
}

#[test]
fn a_guard_blocked_tick_runs_no_effects_and_no_cascade() {
    let (kernel, _collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "never", None)
        .unwrap();
    assert!(!tick.outcome.executed);
    assert!(tick.emits.is_empty());
}

#[test]
fn dispatching_an_unknown_tick_or_trait_is_an_error() {
    let (kernel, _collector) = booted_ticker(false);
    assert!(kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "nope", None)
        .is_err());
    assert!(kernel.program_turn()
        .dispatch_tick("Main", "Ghost", None, "beat", None)
        .is_err());
}

/// std-realtime-chat's composer: SEND persists the draft, then clears it.
fn clearing_composer_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [
                { "name": "id", "type": "string" },
                { "name": "content", "type": "string" }
            ] },
            "traits": [{
                "name": "Composer",
                "linkedEntity": "Note",
                "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [
                        { "from": "ready", "to": "ready", "event": "DRAFT",
                          "effects": [["set", "@entity.content", "@payload.value"]] },
                        {
                            "from": "ready", "to": "ready", "event": "SEND",
                            "guard": ["!=", ["default", "@entity.content", ""], ""],
                            "effects": [
                                ["persist", "create", "Note", { "content": "@entity.content" }],
                                ["set", "@entity.content", ""]
                            ]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

/// The leg replays SEND from the pre-dispatch state, so it must carry the
/// pre-dispatch row: the post-dispatch one has the draft already cleared
/// and fails the replayed guard.
#[test]
fn client_env_leg_carries_the_row_the_event_was_dispatched_against() {
    let (kernel, _collector) = client_kernel_with(clearing_composer_schema());
    kernel.program_turn()
        .dispatch_with_server_leg(
            "App",
            "Composer",
            None,
            "DRAFT",
            Value::object(ValueMap::from_iter([("value".into(), Value::from("hi"))])),
            None,
        )
        .unwrap();
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Composer", None, "SEND", Value::Null, None)
        .unwrap();
    let leg = dispatch
        .server_legs
        .first()
        .expect("persist produces a server leg");
    let row = leg
        .entity_by_trait
        .as_ref()
        .and_then(|m| m.get("Composer"))
        .expect("seed row carried");
    assert_eq!(row.get_path("content").as_deref().and_then(Value::as_str), Some("hi"));
}

fn counted_note_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string", "required": true }, { "name": "count", "type": "number" }] },
            "traits": [{
                "name": "Notes",
                "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
            }]
        }]
    })))
    .unwrap()
}

fn rows_response(rows: serde_json::Value) -> EventResponse {
    let rows: Vec<Value> = from_json_value(&rows).unwrap();
    EventResponse { success: true, data: Some(HashMap::from([("Note".to_string(), rows)])), ..Default::default() }
}

/// G-CROSS-335: a server row is checked where the client folds it in; one that contradicts its entity refuses the
/// response before any row is written.
#[test]
fn a_server_row_that_contradicts_its_entity_refuses_the_whole_fold() {
    let (kernel, _) = client_kernel_with(counted_note_schema());
    let refused = kernel.program_turn().apply_server_response(
        &rows_response(serde_json::json!([{ "id": "n-1", "count": 1 }, { "id": "n-2", "count": "2" }])),
        &HashSet::new(),
    );
    assert!(refused.is_err_and(|e| e.to_string().contains("Note.count")));
    assert!(kernel.entity_source().read("Note", "n-1").is_err(), "nothing was written");
}

#[test]
fn a_mistyped_trait_frame_refuses_the_fold() {
    let (kernel, _) = client_kernel_with(counted_note_schema());
    let frames = crate::effects::FrameDelta::absolute([("Notes".to_string(), from_json_value(&(serde_json::json!({ "count": [] }))).unwrap())]);
    let response = EventResponse { success: true, frames: Some(frames), ..Default::default() };
    assert!(kernel.program_turn().apply_server_response(&response, &HashSet::new()).is_err());
}

#[test]
fn control_fitting_server_rows_fold_and_an_idless_row_is_the_runtime_singleton() {
    let (kernel, _) = client_kernel_with(counted_note_schema());
    kernel.program_turn()
        .apply_server_response(
            &rows_response(serde_json::json!([{ "id": "n-1", "count": 1 }, { "count": 2 }])),
            &HashSet::new(),
        )
        .unwrap();
    assert!(kernel.entity_source().read("Note", "n-1").is_ok());
    assert!(kernel.entity_source().read("Note", RUNTIME_SINGLETON).is_ok());
    assert!(kernel.entity_source().read("Note", "singleton").is_err(), "the literal is the wire's spelling only");
}

fn declared_count_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Counter",
                "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "set" }],
                    "events": [{ "key": "SET", "name": "Set", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                    "transitions": [{ "from": "idle", "to": "set", "event": "SET" }]
                }
            }]
        }]
    })))
    .unwrap()
}

/// G-CROSS-335: a client kernel's UI event is an entry: its payload is checked against the declared event.
#[test]
fn a_client_ui_event_whose_payload_contradicts_its_declaration_is_refused() {
    let (kernel, _) = client_kernel_with(declared_count_schema());
    let payload: Value = from_json_value(&(serde_json::json!({ "n": "one" }))).unwrap();
    assert!(kernel.program_turn().dispatch("Counter", None, "SET", payload).is_err());
    let payload: Value = from_json_value(&(serde_json::json!({ "n": 1 }))).unwrap();
    let outcomes = kernel.program_turn().dispatch("Counter", None, "SET", payload).unwrap();
    assert!(outcomes.iter().any(|(_, r)| r.new_state == "set"), "control: a fitting payload runs");
}

/// G-CROSS-335: an in-process seed is an entry too: a row that contradicts its entity refuses the seed, nothing written.
#[test]
fn an_in_process_seed_whose_row_contradicts_its_entity_is_refused() {
    let bridge = crate::client::bridge::KernelBridge::new(counted_note_schema(), crate::support::SCHEDULER).unwrap();
    let rows = |v: serde_json::Value| -> Vec<Value> { from_json_value(&v).unwrap() };
    let refused = bridge.seed("Note", rows(serde_json::json!([{ "id": "n-1", "count": 1 }, { "id": "n-2", "count": "2" }])));
    assert!(refused.is_err_and(|e| e.contains("Note.count")));
    bridge.seed("Note", rows(serde_json::json!([{ "id": "n-1", "count": 1 }]))).unwrap();
    bridge.seed("Note", rows(serde_json::json!([{ "count": 2 }]))).unwrap();
}
/// `Picker` (`[client]`) asks from its INIT; `Asker` (server) answers with a persist. Mounted in that order, the ask
/// is held for Asker's INIT (EXEC-SEED-2) and runs inside Asker's own seed dispatch.
fn held_client_ask_schema(asker_init_persists: bool) -> OrbitalSchema {
    let asker_init = if asker_init_persists {
        serde_json::json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": [["persist", "create", "Note", {}]] })
    } else {
        serde_json::json!({ "from": "idle", "to": "idle", "event": "INIT" })
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Picker",
                    "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }],
                        "transitions": [{ "from": "idle", "to": "asking", "event": "INIT", "effects": [["emit", "ASK", {}]] }]
                    }
                },
                {
                    "name": "Asker",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "ASK", "triggers": "ASKED", "source": { "kind": "trait", "trait": "Picker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            asker_init,
                            { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["persist", "create", "Note", {}]] }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

/// EXEC-DIST-2 (P-071): a `[client]` emitter's delivery to a server trait leaves at once, naming the listener awaiting
/// its INIT so the host holds it until that INIT runs there.
#[test]
fn a_held_delivery_from_a_client_only_trait_leaves_as_its_own_leg() {
    let (kernel, _collector) = client_kernel_with(held_client_ask_schema(false));
    kernel.program_turn().mount_traits(["Picker", "Asker"]);
    let picker = kernel.program_turn()
        .dispatch_with_server_leg("App", "Picker", None, "INIT", Value::Null, Some("tab-1"))
        .unwrap();
    let legs: Vec<(String, Option<String>, Option<String>)> = picker
        .server_legs
        .iter()
        .map(|l| (l.event.clone(), l.target_trait.clone(), l.source_trait.clone()))
        .collect();
    assert_eq!(legs, vec![("ASKED".to_string(), Some("Asker".to_string()), Some("Picker".to_string()))]);
    let awaiting = picker.server_legs[0].payload.as_ref().and_then(|p| p.get("_awaitingInit")).cloned();
    assert_eq!(awaiting, Some(Value::Array(vec![Value::string("Asker")].into())), "the host holds it until Asker's INIT");
}

#[test]
fn control_a_held_delivery_whose_seed_delegates_still_posts_the_seed_replay_first() {
    let (kernel, _collector) = client_kernel_with(held_client_ask_schema(true));
    kernel.program_turn().mount_traits(["Picker", "Asker"]);
    kernel.program_turn()
        .dispatch_with_server_leg("App", "Picker", None, "INIT", Value::Null, Some("tab-1"))
        .unwrap();
    let asker = kernel.program_turn()
        .dispatch_with_server_leg("App", "Asker", None, "INIT", Value::Null, Some("tab-1"))
        .unwrap();
    let events: Vec<&str> = asker.server_legs.iter().map(|l| l.event.as_str()).collect();
    assert_eq!(events, vec!["INIT"], "the server seed posts only its own INIT; the ask already left");
}

#[test]
fn control_a_server_trait_with_no_held_delivery_posts_only_its_own_replay() {
    let (kernel, _collector) = client_kernel_with(held_client_ask_schema(true));
    kernel.program_turn().mount_traits(["Asker"]);
    let asker = kernel.program_turn()
        .dispatch_with_server_leg("App", "Asker", None, "INIT", Value::Null, Some("tab-1"))
        .unwrap();
    let events: Vec<&str> = asker.server_legs.iter().map(|l| l.event.as_str()).collect();
    assert_eq!(events, vec!["INIT"]);
}
/// `Asker` (`[client]`) asks `Mid` (server, pure), which hands on to `Deep` (server, persists): the browser runs the
/// whole cascade, and the host must run it from `Mid`, the first server trait the client-only emitter reached.
fn client_chain_schema(mid_persists: bool, deep_persists: bool) -> OrbitalSchema {
    let mid_effects = if mid_persists {
        serde_json::json!([["persist", "create", "Note", {}], ["emit", "NEXT", {}]])
    } else {
        serde_json::json!([["emit", "NEXT", {}]])
    };
    let deep_effects = if deep_persists {
        serde_json::json!([["persist", "create", "Note", {}]])
    } else {
        serde_json::json!([])
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Asker",
                    "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "CLICK", "effects": [["emit", "GO", {}]] }
                        ]
                    }
                },
                {
                    "name": "Mid",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "GO", "triggers": "GOT", "source": { "kind": "trait", "trait": "Asker" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "asked", "event": "GOT", "effects": mid_effects }
                        ]
                    }
                },
                {
                    "name": "Deep",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "NEXT", "triggers": "RUN", "source": { "kind": "trait", "trait": "Mid" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "RUN", "effects": deep_effects }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn leg_shapes(legs: &[EventRequest]) -> Vec<(String, Option<String>, Option<String>)> {
    legs.iter()
        .map(|l| {
            (
                l.event.clone(),
                l.target_trait.clone(),
                l.source_trait.clone(),
            )
        })
        .collect()
}

/// EXEC-DIST-10: a server trait a client-only emitter reached is posted as a leg, so the host runs the cascade from it;
/// a deeper trait's server work is that cascade, never a leg of its own (or the host's copy of `Mid` never moves).
#[test]
fn a_client_only_emit_posts_its_first_server_listener_even_when_only_a_deeper_trait_needs_the_server(
) {
    let (kernel, _collector) = client_kernel_with(client_chain_schema(false, true));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Asker", None, "CLICK", Value::Null, Some("tab-1"))
        .unwrap();
    assert_eq!(
        leg_shapes(&dispatch.server_legs),
        vec![(
            "GOT".to_string(),
            Some("Mid".to_string()),
            Some("Asker".to_string())
        )]
    );
}

#[test]
fn control_a_listener_that_needs_the_server_itself_keeps_its_one_leg() {
    let (kernel, _collector) = client_kernel_with(client_chain_schema(true, false));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Asker", None, "CLICK", Value::Null, Some("tab-1"))
        .unwrap();
    assert_eq!(
        leg_shapes(&dispatch.server_legs),
        vec![(
            "GOT".to_string(),
            Some("Mid".to_string()),
            Some("Asker".to_string())
        )]
    );
}

/// G-CROSS-862: `Mid` is server-run, so the host owns its state and decides the hop even when no step of the chain needs
/// the server; `Deep` rides it. With `Mid` and `Deep` `[client]` nothing reaches a server-run trait and nothing is posted.
#[test]
fn control_a_client_chain_with_no_server_work_still_posts_its_first_server_hop() {
    let (kernel, _collector) = client_kernel_with(client_chain_schema(false, false));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Asker", None, "CLICK", Value::Null, Some("tab-1"))
        .unwrap();
    assert_eq!(
        leg_shapes(&dispatch.server_legs),
        vec![("GOT".to_string(), Some("Mid".to_string()), Some("Asker".to_string()))]
    );
    let mut schema = serde_json::to_value(client_chain_schema(false, false)).unwrap();
    for t in schema["orbitals"][0]["traits"].as_array_mut().unwrap() {
        if matches!(t["name"].as_str(), Some("Mid" | "Deep")) {
            t["dispatch"] = serde_json::json!("client");
        }
    }
    let (all_client, _collector) = client_kernel_with(from_json_value(&schema).unwrap());
    let dispatch = all_client.program_turn()
        .dispatch_with_server_leg("App", "Asker", None, "CLICK", Value::Null, Some("tab-1"))
        .unwrap();
    assert!(dispatch.server_legs.is_empty(), "{:?}", dispatch.server_legs);
}

/// The launchpad's CI board: `Board` (`[client]`) asks `Retry` (server, pure), which answers `ATTEMPT` back to `Board`;
/// `Board` then asks `Github` (server, persists). `retry_back` false: `Retry` answers nothing, so the chain stays one hop.
fn client_server_client_server_schema(retry_back: bool, github_persists: bool) -> OrbitalSchema {
    let retry_effects = if retry_back {
        serde_json::json!([["emit", "ATTEMPT", {}]])
    } else {
        serde_json::json!([])
    };
    let github_effects = if github_persists {
        serde_json::json!([["persist", "create", "Note", {}]])
    } else {
        serde_json::json!([])
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Board",
                    "dispatch": "client",
                    "listens": [{ "event": "ATTEMPT", "triggers": "TRY", "source": { "kind": "trait", "trait": "Retry" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["emit", "START", {}]] },
                            { "from": "idle", "to": "idle", "event": "TRY", "effects": [["emit", "READ", {}]] }
                        ]
                    }
                },
                {
                    "name": "Retry",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "START", "triggers": "RUN", "source": { "kind": "trait", "trait": "Board" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "RUN", "effects": retry_effects }
                        ]
                    }
                },
                {
                    "name": "Github",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "READ", "triggers": "FETCH", "source": { "kind": "trait", "trait": "Board" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "FETCH", "effects": github_effects }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

/// EXEC-DIST-10 / EXEC-DIST-2: the host never runs a `[client]` trait, so its cascade from a server hop stops at the
/// client trait; the server trait that client step reaches after the round trip is posted by that later step, not by this one.
#[test]
fn a_server_client_server_chain_posts_only_the_first_server_hop() {
    let (kernel, _collector) = client_kernel_with(client_server_client_server_schema(true, true));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Board", None, "LOAD", Value::Null, Some("tab-1"))
        .unwrap();
    let shapes = leg_shapes(&dispatch.server_legs);
    assert_eq!(shapes, vec![("RUN".to_string(), Some("Retry".to_string()), Some("Board".to_string()))]);
}

#[test]
fn control_a_single_server_hop_posts_exactly_one_leg() {
    let (kernel, _collector) = client_kernel_with(client_server_client_server_schema(false, true));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Board", None, "LOAD", Value::Null, Some("tab-1"))
        .unwrap();
    let shapes = leg_shapes(&dispatch.server_legs);
    assert!(shapes.iter().all(|s| s.1.as_deref() != Some("Github")), "{shapes:?}");
}

fn loading_board_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Board",
                    "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "loading" }],
                        "transitions": [
                            { "from": "idle", "to": "loading", "event": "LOAD", "effects": [["emit", "START", {}]] }
                        ]
                    }
                },
                {
                    "name": "Retry",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "START", "triggers": "RUN", "source": { "kind": "trait", "trait": "Board" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }],
                        "transitions": [
                            { "from": "idle", "to": "running", "event": "RUN", "effects": [["persist", "create", "Note", {}]] }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

/// EXEC-DIST-4: a host's report of a `[client]` trait's state is ignored unless the response shows the host ran it;
/// a server-resident trait's reported state is applied.
#[test]
fn a_server_answer_listing_a_client_trait_idle_leaves_it_loading() {
    let (kernel, _collector) = client_kernel_with(loading_board_schema());
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Board", None, "LOAD", Value::Null, Some("tab-1"))
        .unwrap();
    assert_eq!(dispatch.server_legs.len(), 1);
    let mut states = HashMap::new();
    states.insert("Board".to_string(), "idle".to_string());
    states.insert("Retry".to_string(), "running".to_string());
    let response = EventResponse { success: true, transitioned: true, states, ..Default::default() };
    kernel.program_turn().apply_server_response(&response, &HashSet::new()).unwrap();
    assert_eq!(kernel.program_turn().get_state("Board", None).unwrap().current_state, "loading");
    assert_eq!(kernel.program_turn().get_state("Retry", None).unwrap().current_state, "running");
}

/// A route trait that emits `SUBMIT` (heard only by `Jobs`, an orbital the client program leaves out and lists in
/// `_metadata.serverListens`) and `NOTE` (heard by nobody).
fn server_listen_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Jobs", "listen": {
            "event": "SUBMIT", "triggers": "START", "source": { "kind": "orbital", "orbital": "Main", "trait": "Page" }
        } }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Form", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Page",
                "linkedEntity": "Form",
                "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "RUN", "effects": [["emit", "SUBMIT", { "n": 1 }]] },
                        { "from": "idle", "to": "idle", "event": "TOUCH", "effects": [["emit", "NOTE", {}]] }
                    ]
                },
                "emits": [{ "event": "SUBMIT" }, { "event": "NOTE" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Page" }] }]
        }]
    })))
    .unwrap()
}

// EXEC-DIST-2: an emit only a server-only orbital hears is server work, so the step leaves as a leg (G-CROSS).
#[test]
fn client_env_an_emit_a_server_only_listener_hears_leaves_as_a_leg() {
    let (kernel, _collector) = client_kernel_with(server_listen_schema());
    let dispatch = kernel.program_turn().dispatch_with_server_leg("App", "Page", None, "RUN", Value::Null, None).unwrap();
    assert_eq!(dispatch.server_legs.len(), 1, "the step that emits SUBMIT replays on the host");
    assert_eq!(dispatch.server_legs[0].event, "RUN");
    assert_eq!(dispatch.server_legs[0].target_trait.as_deref(), Some("Page"));
}

#[test]
fn control_client_env_an_emit_nobody_off_the_client_hears_posts_nothing() {
    let (kernel, _collector) = client_kernel_with(server_listen_schema());
    let dispatch = kernel.program_turn().dispatch_with_server_leg("App", "Page", None, "TOUCH", Value::Null, None).unwrap();
    assert!(dispatch.server_legs.is_empty());
}

/// `Worker` and `Relay` are mounted only on `boot` (program-wide, `Relay` hears NOISE); `Viewer` is a `[client]` route trait listening to its `PING`.
fn program_wide_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Viewer", "linkedEntity": "View", "dispatch": "client",
                "listens": [{ "event": "PING", "triggers": "PONG", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Worker" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PONG" }] }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Jobs",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Worker", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "n": 1 }], ["emit", "NOISE", {}]] }] },
                "emits": [{ "event": "PING", "scope": "external" }, { "event": "NOISE", "scope": "external" }]
            }, {
                "name": "Relay", "linkedEntity": "Job", "dispatch": "client",
                "listens": [{ "event": "NOISE", "triggers": "HEARD", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Worker" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }, { "ref": "Relay" }] }]
        }]
    })))
    .unwrap()
}

// EXEC-STORE-4 / EXEC-DIST-9: a host pushes a dispatch only for a trait a browser runs.
#[test]
fn a_store_driver_orbitals_trait_is_not_browser_run() {
    let kernel = server_kernel_with(store_bound_response_schema());
    assert!(!kernel.browser_runs("RowsDriver"));
}

/// A client whose record the browser holds at one version, with a locale bound to its session it has not been sent.
fn client_holding_an_unsent_locale(kernel: &RuntimeKernel) -> u64 {
    let mut shown = EventResponse::default();
    let mut row = ValueMap::default();
    row.insert("id".into(), Value::string("n-1"));
    kernel.host_turn(Some("c-1")).seal_frames(&mut shown, vec![("Listener".to_string(), FrameWrite::Fields(row))]);
    kernel.records.set_locale(&orbital_core_base::session_key::SessionKey::viewer("c-1").unwrap(), Some(Arc::from("sl")));
    shown.frames.expect("the first paint is sealed").to
}

// G-CROSS-1208 / EXEC-DIST-9: a completion the host does not push leaves the client's record where the browser holds
// it, so the locale bound meanwhile reaches the browser on its next delta.
#[test]
fn a_completion_no_browser_takes_leaves_the_clients_record_unsealed() {
    let kernel = server_kernel_with(store_bound_response_schema());
    let held = client_holding_an_unsent_locale(&kernel);
    let mut unpushed = EventResponse::default();
    kernel.host_turn(Some("c-1")).seal_pushed("RowsDriver", &mut unpushed, &[], Some("c-1"));
    assert!(unpushed.frames.is_none());
    let mut next = EventResponse::default();
    kernel.host_turn(Some("c-1")).seal_frames(&mut next, Vec::new());
    let next = next.frames.expect("the bound locale is owed");
    assert_eq!(next.from, held, "the delta continues from the version the browser holds");
    assert_eq!(next.locale.and_then(|locale| locale.code).as_deref(), Some("sl"));
}

#[test]
fn control_a_completion_a_browser_takes_carries_the_unsent_locale() {
    let kernel = server_kernel_with(store_bound_response_schema());
    let held = client_holding_an_unsent_locale(&kernel);
    let mut pushed = EventResponse::default();
    kernel.host_turn(Some("c-1")).seal_pushed("Listener", &mut pushed, &[], Some("c-1"));
    let frames = pushed.frames.expect("the bound locale is owed");
    assert_eq!(frames.from, held);
    assert_eq!(frames.locale.and_then(|locale| locale.code).as_deref(), Some("sl"));
}

/// How many items are released for a push sealed after an unpushed `completing` seal of the same session.
fn released_after_a_seal_of(completing: &str) -> usize {
    let kernel = server_kernel_with(store_bound_response_schema());
    let push = |response: EventResponse| {
        let ran = HostRan { orbital: None, trait_name: "Listener", event: "DONE", payload: &Value::Null, entity_id: None };
        let item = kernel.host_dispatch_item(&ran, response, Some("c-1")).expect("a browser runs Listener");
        kernel.live_release(item).len()
    };
    let locale = |code: &str| kernel.records.set_locale(&orbital_core_base::session_key::SessionKey::viewer("c-1").unwrap(), Some(Arc::from(code)));
    let seal = |trait_name: &str| {
        let mut response = EventResponse::default();
        kernel.host_turn(Some("c-1")).seal_pushed(trait_name, &mut response, &[], Some("c-1"));
        response
    };
    client_holding_an_unsent_locale(&kernel);
    assert_eq!(push(seal("Listener")), 1, "the session's first push");
    locale("de");
    seal(completing);
    push(seal("Listener"))
}

// EXEC-DIST-7: a push waits for every version before it, so a version nobody is sent would hold the asker's for ever.
#[test]
fn a_push_after_an_unpushed_store_driver_step_is_released() {
    assert_eq!(released_after_a_seal_of("RowsDriver"), 1);
}

#[test]
fn control_a_push_after_a_sealed_version_still_unsent_waits() {
    assert_eq!(released_after_a_seal_of("Listener"), 0);
}

/// A program whose browser-run `Viewer` counts its `PONG`s.
fn counting_viewer_kernel() -> Arc<RuntimeKernel> {
    let mut schema = serde_json::to_value(program_wide_schema()).unwrap();
    let view = &mut schema["orbitals"][0];
    view["entity"]["fields"].as_array_mut().unwrap().push(serde_json::json!({ "name": "count", "type": "number" }));
    view["traits"][0]["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["set", "@entity.count", 7]]);
    server_kernel_with(from_json_value(&schema).unwrap())
}

// EXEC-DIST-7 / EXEC-DIST-9: a pushed completion carries the frame writes of the browser-run steps it ran.
#[test]
fn a_non_browser_traits_completion_that_steps_a_browser_trait_is_pushed_with_its_frames() {
    let kernel = counting_viewer_kernel();
    let outcomes = kernel.host_turn(Some("c-1")).dispatch("Viewer", None, "PONG", Value::Null).unwrap();
    let mut response = EventResponse::from_process_results(&outcomes, "Worker", "GO");
    kernel.host_turn(Some("c-1")).seal_pushed("Worker", &mut response, &outcomes, Some("c-1"));
    let ops = serde_json::to_string(&response.frames.as_ref().expect("the write is sealed").ops).unwrap();
    assert!(ops.contains("\"count\":7"), "{ops}");
    let pushed = kernel.completion_push("Worker", response).expect("a browser runs Viewer");
    assert!(pushed.frames.is_some());
}

#[test]
fn control_a_non_browser_completion_that_steps_no_browser_trait_seals_nothing() {
    let kernel = counting_viewer_kernel();
    let outcomes = kernel.program_turn().dispatch("Relay", None, "HEARD", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(_, outcome)| outcome.executed));
    let held = client_holding_an_unsent_locale(&kernel);
    let mut response = EventResponse::from_process_results(&outcomes, "Worker", "GO");
    kernel.host_turn(Some("c-1")).seal_pushed("Worker", &mut response, &outcomes, Some("c-1"));
    assert!(response.frames.is_none());
    let mut next = EventResponse::default();
    kernel.host_turn(Some("c-1")).seal_frames(&mut next, Vec::new());
    assert_eq!(next.frames.expect("the bound locale is owed").from, held);
}

#[test]
fn a_boot_only_trait_is_not_browser_run() {
    let kernel = server_kernel_with(program_wide_schema());
    assert!(!kernel.browser_runs("Worker"));
}

#[test]
fn control_a_page_mounted_trait_is_browser_run_in_both_dispatch_modes() {
    let kernel = server_kernel_with(program_wide_schema());
    assert!(kernel.browser_runs("Viewer"), "dispatch: client");
    let server_mode = server_kernel_with(server_response_schema());
    assert!(server_mode.browser_runs("Listener"), "server-dispatched, not boot-only");
}

// EXEC-DIST-9: every server-run emit is a live candidate; who receives it is decided per client.
#[test]
fn server_run_emits_are_every_boot_trait_emit() {
    let kernel = server_kernel_with(program_wide_schema());
    let events: Vec<String> = kernel.server_run_emits(&worker_response(&kernel)).into_iter().map(|e| e.event).collect();
    assert_eq!(events, ["PING", "NOISE"]);
}

/// [`program_wide_schema`] with `Worker` on a route page: a server-run session trait.
fn route_worker_kernel() -> Arc<RuntimeKernel> {
    let mut schema = serde_json::to_value(program_wide_schema()).unwrap();
    schema["orbitals"][1]["pages"] = serde_json::json!([
        { "name": "Work", "path": "/work", "traits": [{ "ref": "Worker" }] },
        { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Relay" }] }
    ]);
    server_kernel_with(from_json_value(&schema).unwrap())
}

#[test]
fn a_session_server_traits_emits_are_no_other_connections() {
    let kernel = route_worker_kernel();
    let items = kernel.live_items_of(&worker_response(&kernel), Some("tab-a"));
    assert!(items.is_empty(), "{items:?}");
}

#[test]
fn a_session_server_traits_completion_reaches_the_asking_tab_once() {
    let kernel = route_worker_kernel();
    let ran = HostRan { orbital: None, trait_name: "Worker", event: "GO", payload: &Value::Null, entity_id: None };
    let items = kernel.live_items_of_completion(&ran, worker_response(&kernel), Some("tab-a"));
    assert!(!items.iter().any(|i| i.dispatch.is_none() && i.target == crate::effects::LiveTarget::Origin));
    let pushed = items.iter().find_map(|i| i.dispatch.as_ref()).expect("the asker folds the completion");
    assert!(pushed.response.emitted_events.iter().any(|e| e.event == "PING"));
}

#[test]
fn a_session_server_traits_persist_success_is_one_live_item() {
    let kernel = route_worker_kernel();
    let mut response = worker_response(&kernel);
    response.emitted_events[0].source.as_mut().unwrap().persist_success = Some(true);
    let items = kernel.live_items_of(&response, Some("tab-a"));
    assert_eq!(items.iter().filter(|i| i.event == "PING").count(), 1);
}

/// EXEC-DIST-8, EXEC-DIST-9: a trait a `boot` page mounts steps in the program whatever mode it declares, so what it says
/// to another such trait stays with the host: a browser handed it steps its own copy of that work and posts the outcome.
#[test]
fn a_program_wide_client_traits_emit_to_program_wide_work_stays_with_the_host() {
    let run = |dispatch: Option<&str>| {
        let mut schema = serde_json::to_value(program_wide_schema()).unwrap();
        let worker = schema["orbitals"].as_array_mut().unwrap().iter_mut().flat_map(|o| o["traits"].as_array_mut().unwrap()).find(|t| t["name"] == "Worker").unwrap();
        if let Some(dispatch) = dispatch {
            worker["dispatch"] = serde_json::json!(dispatch);
        }
        let kernel = server_kernel_with(from_json_value(&schema).unwrap());
        let view = kernel.client_view_for(worker_response(&kernel), Some("tab-a")).unwrap();
        view.emitted_events.into_iter().map(|e| e.event).collect::<Vec<_>>()
    };
    assert_eq!(run(None), ["PING"], "control: the browser hears the one its own trait listens to");
    assert_eq!(run(Some("client")), ["PING"], "NOISE has only a boot-only listener");
}

/// The browser-run `Viewer` emits an external `SEEN` on `PONG`.
fn emitting_viewer_response(kernel: &RuntimeKernel) -> EventResponse {
    let outcomes = kernel.program_turn().dispatch("Viewer", None, "PONG", Value::Null).unwrap();
    let mut response = kernel.program_turn().response_for(&outcomes, "Viewer", "PONG");
    kernel.stamp_emitted_sources(&mut response);
    assert!(response.emitted_events.iter().any(|e| e.event == "SEEN"));
    response
}

fn emitting_viewer_kernel() -> Arc<RuntimeKernel> {
    let mut schema = serde_json::to_value(program_wide_schema()).unwrap();
    let viewer = &mut schema["orbitals"][0]["traits"][0];
    viewer["emits"] = serde_json::json!([{ "event": "SEEN", "scope": "external" }]);
    viewer["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["emit", "SEEN", {}]]);
    server_kernel_with(from_json_value(&schema).unwrap())
}

#[test]
fn control_a_browser_run_traits_emit_is_no_live_candidate() {
    let kernel = emitting_viewer_kernel();
    assert!(kernel.server_run_emits(&emitting_viewer_response(&kernel)).is_empty());
}

fn worker_response(kernel: &RuntimeKernel) -> EventResponse {
    let outcomes = kernel.program_turn().dispatch("Worker", None, "GO", Value::Null).unwrap();
    let mut response = kernel.program_turn().response_for(&outcomes, "Worker", "GO");
    kernel.stamp_emitted_sources(&mut response);
    response
}

// G-CROSS-855: one kernel function makes the live items of a response for every host.
#[test]
fn a_program_wide_traits_emits_are_no_other_connections_when_someone_asked() {
    let kernel = server_kernel_with(program_wide_schema());
    let items = kernel.live_items_of(&worker_response(&kernel), Some("tab-a"));
    assert!(items.is_empty(), "{items:?}");
}

#[test]
fn control_a_program_wide_traits_emits_are_every_connections_when_nobody_asked() {
    let kernel = server_kernel_with(program_wide_schema());
    let items = kernel.live_items_of(&worker_response(&kernel), None);
    assert_eq!(items.iter().map(|i| i.event.as_str()).collect::<Vec<_>>(), ["PING", "NOISE"]);
    assert!(items.iter().all(|i| i.target == crate::effects::LiveTarget::Peers));
}

#[test]
fn control_a_browser_run_traits_response_makes_no_live_items() {
    let kernel = emitting_viewer_kernel();
    assert!(kernel.live_items_of(&emitting_viewer_response(&kernel), Some("tab-a")).is_empty());
}

#[test]
fn a_completions_program_wide_emit_reaches_the_asking_tab_alone() {
    let kernel = server_kernel_with(program_wide_schema());
    let ran = HostRan { orbital: None, trait_name: "Worker", event: "GO", payload: &Value::Null, entity_id: None };
    let items = kernel.live_items_of_completion(&ran, worker_response(&kernel), Some("tab-a"));
    let targets: Vec<_> = items.iter().map(|i| (i.event.as_str(), i.target)).collect();
    use crate::effects::LiveTarget::Origin;
    assert_eq!(targets, [("PING", Origin), ("NOISE", Origin)]);
    assert!(items.iter().all(|i| i.dispatch.is_none()), "a boot-only completion stepped nothing a browser runs");
}

#[test]
fn edge_a_completion_nobody_asked_for_reaches_every_connection_once() {
    let kernel = server_kernel_with(program_wide_schema());
    let ran = HostRan { orbital: None, trait_name: "Worker", event: "GO", payload: &Value::Null, entity_id: None };
    assert_eq!(kernel.live_items_of_completion(&ran, worker_response(&kernel), None).len(), 2);
}

/// The launchpad's shape: `Meter` (a boot trait over a `[runtime]` entity, no read policy, as std-system-stats' SystemStatsRun
/// declares none) emits an external `STATS_READ`; `Home` is a `[client]` route trait that names its source by trait name only.
fn stats_meter_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Launchpad",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Meter", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [{ "from": "ready", "to": "ready", "event": "STATS_FINISH", "effects": [["emit", "STATS_READ", { "memoryTotal": 1 }]] }] },
                "ticks": [{ "name": "sampleDue", "interval": 1000, "background": true, "effects": [["emit", "STATS_FINISH", {}]] }],
                "emits": [{ "event": "STATS_READ", "scope": "external" }]
            }, {
                "name": "Home", "linkedEntity": "Run", "dispatch": "client",
                "listens": [{ "event": "STATS_READ", "triggers": "STATS_READ", "source": { "kind": "trait", "trait": "Meter" } }],
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [{ "from": "ready", "to": "ready", "event": "STATS_READ" }] }
            }],
            "pages": [
                { "name": "Page", "path": "/", "traits": [{ "ref": "Home" }] },
                { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Meter" }] }
            ]
        }]
    })))
    .unwrap()
}

fn meter_response(kernel: &RuntimeKernel) -> EventResponse {
    let outcomes = kernel.program_turn().dispatch("Meter", None, "STATS_FINISH", Value::Null).unwrap();
    let mut response = kernel.program_turn().response_for(&outcomes, "Meter", "STATS_FINISH");
    kernel.stamp_emitted_sources(&mut response);
    response
}

fn roleless_member() -> Value {
    Value::object(ValueMap::from_iter([("id".into(), Value::from("member-1"))]))
}

// Suspect 1 (the launchpad's stats never reach the browser): a name-only `Trait.EVENT` listen source must match the boot emit.
#[test]
fn live_stats_1_a_name_only_listen_source_matches_a_boot_traits_emit() {
    let kernel = server_kernel_with(stats_meter_schema());
    let events: Vec<String> = kernel.server_run_emits(&meter_response(&kernel)).into_iter().map(|e| e.event).collect();
    assert_eq!(events, ["STATS_READ"]);
}

// Suspect 2: the item is numbered into the window of a client that opened a stream, and of no other.
#[test]
fn live_stats_2_a_program_wide_emit_reaches_the_client_that_opened_a_stream() {
    let kernel = server_kernel_with(stats_meter_schema());
    kernel.mount_client("tab-a", "Launchpad", ["Home"]);
    let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
    let items = kernel.live_items_of(&meter_response(&kernel), None);
    assert_eq!(items.len(), 1, "the tick's emit is one live item");
    let reached: Vec<String> = items.iter().flat_map(|item| kernel.live_publish(item)).collect();
    assert_eq!(reached, ["tab-a"]);
    assert_eq!(stream.next(&kernel).unwrap().map(|frame| frame.item.event).as_deref(), Some("STATS_READ"));
}

#[test]
fn control_live_stats_2_a_client_with_no_open_stream_gets_nothing() {
    let kernel = server_kernel_with(stats_meter_schema());
    kernel.mount_client("tab-a", "Launchpad", ["Home"]);
    kernel.mount_client("tab-b", "Launchpad", ["Home"]);
    let _open = kernel.open_live_stream("tab-a", None).unwrap();
    let _unmounted = kernel.open_live_stream("tab-c", None).unwrap();
    let items = kernel.live_items_of(&meter_response(&kernel), None);
    let reached: Vec<String> = items.iter().flat_map(|item| kernel.live_publish(item)).collect();
    assert_eq!(reached, ["tab-a"], "tab-c mounted nothing");
    assert!(!reached.iter().any(|client| client == "tab-b"));
    assert_eq!(kernel.live_kept("tab-b"), 0);
}

// Suspect 3: a viewer signed in with no role (what a fresh sign-in is) may read the emitter's entity row.
#[test]
fn live_stats_3_a_signed_in_viewer_with_no_role_may_read_the_emit() {
    let kernel = server_kernel_with(stats_meter_schema());
    let item = kernel.live_items_of(&meter_response(&kernel), None).remove(0);
    let mut payload = item.payload.clone();
    kernel.strip_payload(Some(&item.source), &item.event, &mut payload, crate::entity_access::Judge { user: &roleless_member(), program: false, step: None }).unwrap();
    assert_eq!(payload, item.payload);
}

#[test]
fn live_stats_3_a_stream_bound_to_a_signed_in_member_is_reached() {
    let kernel = server_kernel_with(stats_meter_schema());
    kernel.mount_client("tab-a", "Launchpad", ["Home"]);
    let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
    kernel.host_turn(Some("tab-a")).bind_test_identity(roleless_member());
    let item = kernel.live_items_of(&meter_response(&kernel), None).remove(0);
    assert_eq!(kernel.live_publish(&item), ["tab-a"]);
    assert_eq!(stream.next(&kernel).unwrap().map(|frame| frame.item.event).as_deref(), Some("STATS_READ"));
}

#[test]
fn a_completion_that_stepped_a_browser_trait_is_a_dispatch_item_for_the_asking_tab() {
    let kernel = server_kernel_with(program_wide_schema());
    let outcomes = kernel.program_turn().dispatch("Viewer", None, "PONG", Value::Null).unwrap();
    let mut response = kernel.program_turn().response_for(&outcomes, "Viewer", "PONG");
    kernel.stamp_emitted_sources(&mut response);
    kernel.stamp_hops(&mut response, &outcomes);
    let ran = HostRan { orbital: None, trait_name: "Viewer", event: "PONG", payload: &Value::Null, entity_id: None };
    let item = kernel.host_dispatch_item(&ran, response.clone(), Some("tab-a")).expect("a browser runs Viewer");
    let frame = item.frame_value().unwrap();
    assert_eq!(serde_json::to_value(&frame).unwrap()["type"], "dispatch");
    assert!(kernel.host_dispatch_item(&ran, response, None).is_none(), "control: no asking tab, no dispatch");
}

fn viewer_completion_response(kernel: &RuntimeKernel) -> EventResponse {
    let outcomes = kernel.program_turn().dispatch("Viewer", None, "PONG", Value::Null).unwrap();
    let mut response = kernel.program_turn().response_for(&outcomes, "Viewer", "PONG");
    kernel.stamp_emitted_sources(&mut response);
    kernel.stamp_hops(&mut response, &outcomes);
    response
}

#[test]
fn a_completion_naming_no_entity_yields_the_singletons_items() {
    let kernel = server_kernel_with(program_wide_schema());
    let ran = HostRan { orbital: None, trait_name: "Viewer", event: "PONG", payload: &Value::Null, entity_id: None };
    let items = kernel.live_items_of_completion(&ran, viewer_completion_response(&kernel), Some("tab-a"));
    let dispatch = items.iter().find_map(|i| i.dispatch.as_ref()).expect("the dispatch item");
    assert_eq!(dispatch.request.entity_id.as_deref(), Some("singleton"));
}

#[test]
fn control_a_completion_naming_an_entity_keeps_it_in_its_items() {
    let kernel = server_kernel_with(program_wide_schema());
    let ran = HostRan { orbital: None, trait_name: "Viewer", event: "PONG", payload: &Value::Null, entity_id: Some("row-1") };
    let items = kernel.live_items_of_completion(&ran, viewer_completion_response(&kernel), Some("tab-a"));
    let dispatch = items.iter().find_map(|i| i.dispatch.as_ref()).expect("the dispatch item");
    assert_eq!(dispatch.request.entity_id.as_deref(), Some("row-1"));
}

fn host_painted_shelf_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [{
                "name": "Shelf",
                "linkedEntity": "Item",
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "browsing" }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "LOADED", "name": "Loaded" }, { "key": "OPEN", "name": "Open" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "loading" }]] },
                        { "from": "loading", "to": "browsing", "event": "LOADED", "effects": [["render-ui", "main", { "type": "data-list", "entity": "@payload.data" }]] },
                        { "from": "browsing", "to": "browsing", "event": "OPEN", "guard": ["=", 1, 2], "effects": [["render-ui", "main", { "type": "typography", "content": "detail" }]] }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

fn host_paint(content: serde_json::Value) -> EventResponse {
    EventResponse {
        success: true,
        states: HashMap::from([("Shelf".to_string(), "browsing".to_string())]),
        client_effects_by_trait: Some(vec![crate::effects::response::ClientEffectByTrait {
            trait_name: "Shelf".to_string(),
            effect: orbital_core_base::client_effect::ClientEffect::RenderUi { slot: "main".to_string(), config: from_json_value(&content).unwrap() },
            event: None,
            from_state: None,
            callsite_payload: None,
            repaint: None,
        }]),
        ..Default::default()
    }
}

fn repainted_main(outcomes: &[(String, ProcessEventResult)]) -> Vec<serde_json::Value> {
    outcomes
        .iter()
        .flat_map(|(_, result)| result.effect_results.iter())
        .filter_map(|er| match &er.effect {
            Effect::RenderUi { slot, content } if slot == "main" => Some(orbital_core_base::json_value::value_to_json(content)),
            _ => None,
        })
        .collect()
}

/// EXEC-STEP-5 with EXEC-RENDER-4, on a client: a slot the host painted (a server leg's render) is what the slot holds, so
/// a step that does not fire repaints that, never the entering transition's render evaluated against the new event's payload.
#[test]
fn an_unfired_step_on_a_client_repaints_what_the_host_painted() {
    let (kernel, _) = client_kernel_with(host_painted_shelf_schema());
    let rows = serde_json::json!({ "type": "data-list", "entity": [{ "id": "a" }, { "id": "b" }] });
    kernel.program_turn().apply_server_response(&host_paint(rows.clone()), &HashSet::new()).unwrap();
    let click: Value = from_json_value(&(serde_json::json!({ "id": "a" }))).unwrap();
    let outcomes = kernel.program_turn().dispatch("Shelf", None, "OPEN", click).unwrap();
    assert!(outcomes.iter().all(|(_, result)| !result.executed), "control: the guard refuses, so the step does not fire");
    assert_eq!(repainted_main(&outcomes), [rows], "the list keeps its rows");
}

#[test]
fn control_an_unfired_step_on_a_client_the_host_never_painted_shows_the_entering_render() {
    let (kernel, _) = client_kernel_with(host_painted_shelf_schema());
    let outcomes = kernel.program_turn().dispatch("Shelf", None, "OPEN", Value::Null).unwrap();
    assert_eq!(repainted_main(&outcomes), [serde_json::json!({ "type": "typography", "content": "loading" })]);
}

/// `Viewer` (a `[client]` route trait) writes `Member` itself on `TRY`, and on `ASK` emits `CLAIM`, which `Claimer` (mounted
/// only on `boot`, so the program session steps it) turns into the same write.
fn server_field_schema() -> OrbitalSchema {
    let write = |event: &str, team: &str| serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": [["persist", "update", "Member", { "id": "u1", "teamId": team }]] });
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Member", "persistence": "persistent", "collection": "members",
                "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" },
                           { "name": "teamId", "type": "string", "update": { "server": "set by the membership flow" } }] },
            "traits": [{
                "name": "Viewer", "linkedEntity": "Member", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    write("TRY", "t-viewer"),
                    { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "CLAIM", {}]] }] },
                "emits": [{ "event": "CLAIM", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Jobs",
            "entity": { "name": "Member", "persistence": "persistent", "collection": "members",
                "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" },
                           { "name": "teamId", "type": "string", "update": { "server": "set by the membership flow" } }] },
            "traits": [{
                "name": "Claimer", "linkedEntity": "Member",
                "listens": [{ "event": "CLAIM", "triggers": "CLAIMED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [write("CLAIMED", "t-program")] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Claimer" }] }]
        }]
    })))
    .unwrap()
}

fn member_team(cache: &InMemoryEntityCache) -> Value {
    cache.read("Member", "u1").unwrap().get_path("teamId").map(std::borrow::Cow::into_owned).unwrap_or(Value::Null)
}

/// `schema` with its second orbital's `Claimer` stating `stepOwner: program`.
fn program_claimer(schema: OrbitalSchema) -> OrbitalSchema {
    let mut schema = serde_json::to_value(schema).unwrap();
    schema["orbitals"][1]["traits"][0]["config"] = serde_json::json!({ "stepOwner": { "type": "string", "default": "program" } });
    from_json_value(&schema).unwrap()
}

// EXEC-FIELD-1: a `server` field changes only in a program-session step.
#[test]
fn a_viewer_session_cannot_write_a_server_field_but_the_program_session_step_it_asked_for_can() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(program_claimer(server_field_schema())).unwrap();
    cache.write("Member", "u1", &from_json_value(&(serde_json::json!({ "id": "u1", "name": "Ada", "teamId": "" }))).unwrap()).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    let tried = turn.dispatch("Viewer", None, "TRY", Value::Null).unwrap();
    assert!(tried.iter().all(|(_, r)| r.effect_results.iter().all(|e| !e.is_executed())), "{tried:?}");
    assert_eq!(member_team(&cache), Value::string(""), "the viewer's own write of a server field is refused");
    turn.dispatch("Viewer", None, "ASK", Value::Null).unwrap();
    assert_eq!(member_team(&cache), Value::string("t-program"), "the program-session step wrote it");
}

/// `Viewer` (a `[client]` route trait) creates an `Invite` itself on `TRY`, and on `ASK` emits `CLAIM`, which `Claimer` (mounted
/// only on `boot`, so the program session steps it) turns into the same create.
fn server_create_schema() -> OrbitalSchema {
    let invite = || serde_json::json!({ "name": "Invite", "persistence": "persistent", "collection": "invites",
        "access_waivers": { "create_server": "created when an invite is accepted, after the server checks it" }, "read_policy": true, "update_policy": true, "delete_policy": true,
        "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] });
    let create = |event: &str, id: &str| serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": [["persist", "create", "Invite", { "id": id, "name": "Ada" }]] });
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": invite(),
            "traits": [{
                "name": "Viewer", "linkedEntity": "Invite", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    create("TRY", "i-viewer"),
                    { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "CLAIM", {}]] }] },
                "emits": [{ "event": "CLAIM", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Jobs",
            "entity": invite(),
            "traits": [{
                "name": "Claimer", "linkedEntity": "Invite",
                "listens": [{ "event": "CLAIM", "triggers": "CLAIMED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [create("CLAIMED", "i-program")] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Claimer" }] }]
        }]
    })))
    .unwrap()
}

// EXEC-FIELD-1: a batch update is pushed to the store as a predicate of the rule, which reads the program fact too.
#[test]
fn a_boot_steps_batch_update_passes_an_update_rule_that_admits_the_program() {
    let run = |dispatcher: &str| {
        let mut schema = serde_json::to_value(server_create_schema()).unwrap();
        for orbital in 0..2 {
            let entity = &mut schema["orbitals"][orbital]["entity"];
            entity["update_policy"] = serde_json::json!(["=", "@user.program", true]);
            entity["access_waivers"].as_object_mut().unwrap().remove("update");
        }
        schema["orbitals"][1]["traits"][0]["stateMachine"]["transitions"] = serde_json::json!([{ "from": "idle", "to": "idle", "event": "CLAIMED",
            "effects": [["persist", "batch", ["array/map", ["array/range", 0, 1], ["fn", "i", ["array/concat", ["update", "Invite", "i-old"], [{ "name": "Grace" }]]]]]] }]);
        let cache = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        let schema = from_json_value(&schema).unwrap();
        kernel.register_schema(if dispatcher == "program" { program_claimer(schema) } else { schema }).unwrap();
        cache.create("Invite", &from_json_value(&serde_json::json!({ "id": "i-old", "name": "Ada" })).unwrap()).unwrap();
        match dispatcher {
            "program" => kernel.host_turn(Some("s1")).dispatch("Viewer", None, "ASK", Value::Null).map(drop).unwrap(),
            _ => kernel.host_turn(Some("s1")).dispatch("Claimer", None, "CLAIMED", Value::Null).map(drop).unwrap(),
        }
        cache.find("Invite", "i-old").unwrap().unwrap().get_path("name").as_deref().and_then(Value::as_str).map(str::to_string)
    };
    assert_eq!(run("program").as_deref(), Some("Grace"));
    assert_eq!(run("viewer").as_deref(), Some("Ada"), "control: a viewer's step carries no program fact");
}

#[test]
fn a_viewer_session_cannot_create_a_server_created_row_but_the_program_session_step_it_asked_for_can() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(program_claimer(server_create_schema())).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    let tried = turn.dispatch("Viewer", None, "TRY", Value::Null).unwrap();
    assert!(tried.iter().all(|(_, r)| r.effect_results.iter().all(|e| !e.is_executed())), "{tried:?}");
    assert!(
        tried.iter().flat_map(|(_, r)| r.effect_results.iter()).any(|e| e.code == Some(crate::effects::response::ServerEffectCode::Denied)),
        "the viewer's create is denied: {tried:?}"
    );
    assert!(cache.find("Invite", "i-viewer").unwrap().is_none(), "the viewer's own create is refused");
    turn.dispatch("Viewer", None, "ASK", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_some(), "the program-session step created it");
}

/// [`server_create_schema`] with `Claimer` stating `owner` by its `stepOwner` knob and mounted on `protocol` (`boot`, or a route page).
fn server_create_schema_owned(owner: &str, protocol: Option<&str>) -> OrbitalSchema {
    let mut schema = serde_json::to_value(server_create_schema()).unwrap();
    let jobs = &mut schema["orbitals"][1];
    jobs["traits"][0]["config"] = serde_json::json!({ "stepOwner": { "type": "string", "default": owner } });
    jobs["pages"][0] = match protocol {
        Some(protocol) => serde_json::json!({ "name": "Bg", "path": "", "protocol": protocol, "traits": [{ "ref": "Claimer" }] }),
        None => serde_json::json!({ "name": "Bg", "path": "/bg", "traits": [{ "ref": "Claimer" }] }),
    };
    from_json_value(&schema).unwrap()
}

// EXEC-OWNER-1
#[test]
fn a_boot_trait_that_states_the_viewer_as_its_step_owner_is_no_program_session_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema_owned("viewer", Some("boot"))).unwrap();
    assert!(!kernel.program_wide("Claimer"), "the knob wins over the boot mount");
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Viewer", None, "ASK", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_none(), "a viewer-owned step is refused the `@create server` row");
}

#[test]
fn a_route_trait_that_states_the_program_as_its_step_owner_steps_in_the_program_session() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema_owned("program", None)).unwrap();
    assert!(kernel.program_wide("Claimer"), "the knob wins over the route mount");
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Viewer", None, "ASK", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_some(), "a program-owned step creates the `@create server` row");
}

#[test]
fn a_trait_that_states_no_step_owner_keeps_the_mount_rule() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema()).unwrap();
    assert!(kernel.program_wide("Claimer"), "mounted only on boot");
    assert!(!kernel.program_wide("Viewer"), "mounted on a route page");
}

#[test]
fn a_trait_that_states_the_row_as_its_step_owner_is_a_row_owner() {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema_owned("row", Some("boot"))).unwrap();
    assert_eq!(kernel.owner_class("Claimer"), crate::kernel::owners::OwnerClass::Row);
    assert!(!kernel.program_wide("Claimer"));
}

// EXEC-BOUND-9
#[test]
fn the_stored_owner_class_is_the_declared_placement() {
    use crate::kernel::owners::OwnerClass;
    let stored = |schema: OrbitalSchema| {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        kernel.program().owner_classes.get("Claimer").copied()
    };
    let mut keyed = serde_json::to_value(server_create_schema()).unwrap();
    keyed["orbitals"][1]["traits"][0]["listens"][0]["key"] = serde_json::json!("@payload.id");
    let mut endpoint = serde_json::to_value(server_create_schema()).unwrap();
    endpoint["orbitals"][1]["pages"][0]["protocol"] = serde_json::json!("http");

    assert_eq!(stored(server_create_schema()), Some(OwnerClass::Shared), "boot page");
    assert_eq!(stored(from_json_value(&keyed).unwrap()), Some(OwnerClass::Row), "keyed");
    assert_eq!(stored(from_json_value(&endpoint).unwrap()), Some(OwnerClass::Session), "http endpoint page");
    let route = server_create_schema_owned("viewer", None);
    assert_eq!(stored(route), Some(OwnerClass::Session), "route page");
}

// EXEC-TRACE-3
#[test]
fn the_stored_owner_line_is_the_line_that_placed_the_trait() {
    use crate::kernel::DeclaredKind;
    let stored = |schema: OrbitalSchema| {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        kernel.program().owner_lines.get("Claimer").map(|line| (line.kind, line.page.is_some()))
    };
    let mut keyed = serde_json::to_value(server_create_schema()).unwrap();
    keyed["orbitals"][1]["traits"][0]["listens"][0]["key"] = serde_json::json!("@payload.id");
    let mut endpoint = serde_json::to_value(server_create_schema()).unwrap();
    endpoint["orbitals"][1]["pages"][0]["protocol"] = serde_json::json!("http");

    assert_eq!(stored(server_create_schema()), Some((DeclaredKind::PagePlacement, true)), "boot page");
    assert_eq!(stored(from_json_value(&keyed).unwrap()), Some((DeclaredKind::PerKey, false)), "keyed");
    assert_eq!(stored(from_json_value(&endpoint).unwrap()), Some((DeclaredKind::PagePlacement, true)), "http endpoint page");
    assert_eq!(stored(server_create_schema_owned("program", None)), Some((DeclaredKind::StepOwner, false)), "stepOwner program");
    assert_eq!(stored(server_create_schema_owned("viewer", None)), Some((DeclaredKind::StepOwner, false)), "stepOwner viewer");
}

#[test]
fn registering_a_program_again_replaces_the_stored_owner_class() {
    use crate::kernel::owners::OwnerClass;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema_owned("program", None)).unwrap();
    assert_eq!(kernel.owner_class("Claimer"), OwnerClass::Shared);
    kernel.reregister_schema(server_create_schema_owned("row", None)).unwrap();
    assert_eq!(kernel.owner_class("Claimer"), OwnerClass::Row);
}

/// `Viewer` (a server-run route trait) hands `MADE`'s payload to `Claimer` (mounted only on `boot`), which creates the
/// `Invite` it names. `MADE` is meant to arrive only as the success route of `Viewer`'s own persist.
fn handover_schema() -> OrbitalSchema {
    let invite = || serde_json::json!({ "name": "Invite", "persistence": "persistent", "collection": "invites",
        "access_waivers": { "create_server": "created after the server checks the asker" }, "read_policy": true, "update_policy": true, "delete_policy": true,
        "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] });
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": invite(),
            "traits": [{
                "name": "Viewer", "linkedEntity": "Invite",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "MADE", "effects": [["emit", "CLAIM", { "teamId": "@payload.id" }]] }] },
                "emits": [{ "event": "CLAIM", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Jobs",
            "entity": invite(),
            "traits": [{
                "name": "Claimer", "linkedEntity": "Invite",
                "listens": [{ "event": "CLAIM", "triggers": "CLAIMED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "CLAIMED", "effects": [["persist", "create", "Invite", { "id": "@payload.teamId", "name": "x" }]] }] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Claimer" }] }]
        }]
    })))
    .unwrap()
}

// An event is not a trust boundary: a session's client may send any event of a session-run trait with any payload, so a
// program-session step is trusted for who runs it and must check what it is handed itself (EXEC-FIELD-2).
#[test]
fn a_route_event_a_session_sends_itself_reaches_the_program_session_step_with_its_payload() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(program_claimer(handover_schema())).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    let forged: Value = from_json_value(&(serde_json::json!({ "id": "forged" }))).unwrap();
    let outcomes = turn.dispatch("Viewer", None, "MADE", forged).unwrap();
    assert!(cache.find("Invite", "forged").unwrap().is_some(), "the program-session step ran on the payload the session sent: {outcomes:?}");
}

#[test]
fn control_a_session_dispatching_a_boot_only_trait_itself_is_not_a_program_session_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(handover_schema()).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    let direct: Value = from_json_value(&(serde_json::json!({ "teamId": "direct" }))).unwrap();
    let outcomes = turn.dispatch("Claimer", None, "CLAIMED", direct).unwrap();
    assert!(cache.find("Invite", "direct").unwrap().is_none(), "a session's own dispatch of the boot trait created a server-created row: {outcomes:?}");
}

/// Whether `trait_name`'s `event` from a session creates the `Invite` `id`, posted by an outside caller to `posted_to`.
fn created_when_posted(schema: OrbitalSchema, posted_to: Option<&str>, (trait_name, event): (&str, &str), payload: serde_json::Value, id: &str) -> bool {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    let turn = kernel.host_turn(Some("s1")).posted_to(posted_to.map(|name| [name.to_string()].into()));
    let _ = turn.dispatch(trait_name, None, event, from_json_value(&payload).unwrap()).unwrap();
    cache.find("Invite", id).unwrap().is_some()
}

#[test]
fn an_outside_request_addressed_to_a_program_owned_trait_runs_it_as_the_caller() {
    let posted = |to| created_when_posted(program_claimer(handover_schema()), to, ("Claimer", "CLAIMED"), serde_json::json!({ "teamId": "direct" }), "direct");
    assert!(!posted(Some("Claimer")), "a client's event on a `stepOwner: program` trait created a server-created row");
    assert!(posted(None), "control: the program's own dispatch of it does");
}

#[test]
fn a_trait_an_outside_request_addressed_gains_no_authority_through_its_own_emit() {
    let bouncing = || {
        let mut schema = serde_json::to_value(program_claimer(handover_schema())).unwrap();
        let claimer = &mut schema["orbitals"][1]["traits"][0];
        claimer["emits"] = serde_json::json!([{ "event": "AGAIN", "scope": "external" }]);
        claimer["listens"].as_array_mut().unwrap().push(serde_json::json!({ "event": "AGAIN", "triggers": "AGAINED", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Claimer" } }));
        claimer["stateMachine"]["transitions"] = serde_json::json!([
            { "from": "idle", "to": "idle", "event": "CLAIMED", "effects": [["emit", "AGAIN", {}]] },
            { "from": "idle", "to": "idle", "event": "AGAINED", "effects": [["persist", "create", "Invite", { "id": "bounced", "name": "x" }]] }]);
        from_json_value::<OrbitalSchema>(&schema).unwrap()
    };
    let posted = |to| created_when_posted(bouncing(), to, ("Claimer", "CLAIMED"), serde_json::json!({ "teamId": "t" }), "bounced");
    assert!(!posted(Some("Claimer")));
    assert!(posted(None), "control: the program's own dispatch reaches the create");
}

#[test]
fn control_an_entry_trait_an_outside_request_addressed_still_sends_to_the_program_owned_writer() {
    assert!(created_when_posted(program_claimer(handover_schema()), Some("Viewer"), ("Viewer", "MADE"), serde_json::json!({ "id": "sent" }), "sent"));
}

/// `Viewer` (server-run) hands `MADE`'s team id to `Claimer` (boot only), whose step fetches the `Team` and creates an
/// `Invite` only when the team's owner is the `@user` the step reads. `LOOK` fetches a team as the viewer.
fn checking_schema() -> OrbitalSchema {
    let invite = || serde_json::json!({ "name": "Invite", "persistence": "persistent", "collection": "invites",
        "access_waivers": { "create_server": "created after the server checks the asker" }, "read_policy": true, "update_policy": true, "delete_policy": true,
        "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] });
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Team", "persistence": "persistent", "collection": "teams",
                "create_policy": true, "update_policy": true, "delete_policy": true,
                "read_policy": ["=", "@entity.ownerId", "@user.id"],
                "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }] },
            "traits": [{
                "name": "Viewer", "linkedEntity": "Team",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "MADE", "effects": [["emit", "CLAIM", { "teamId": "@payload.id" }]] },
                    { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Team", { "id": "@payload.id", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] }] },
                "emits": [{ "event": "CLAIM", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Jobs",
            "entity": invite(),
            "traits": [{
                "name": "Claimer", "linkedEntity": "Invite",
                "listens": [{ "event": "CLAIM", "triggers": "CLAIMED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "CLAIMED", "effects": [["fetch", "Team", { "id": "@payload.teamId", "emit": { "success": "TEAM_READ", "failure": "TEAM_UNREAD" } }]] },
                    { "from": "idle", "to": "idle", "event": "TEAM_READ",
                      "guard": ["=", ["object/get", "@payload.data", "ownerId"], "@user.id"],
                      "effects": [["persist", "create", "Invite", {
                          "id": ["str/concat", "m-", ["object/get", "@payload.data", "id"], "-", "@user.id"], "name": "x" }]] }] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Claimer" }] }]
        }]
    })))
    .unwrap()
}

fn checking_kernel() -> (Arc<InMemoryEntityCache>, Arc<RuntimeKernel>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(program_claimer(checking_schema())).unwrap();
    for (id, owner) in [("t-own", "u1"), ("t-other", "u2")] {
        cache.write("Team", id, &from_json_value(&(serde_json::json!({ "id": id, "ownerId": owner }))).unwrap()).unwrap();
    }
    (cache, kernel)
}

fn signed_in_member() -> Value {
    from_json_value(&(serde_json::json!({ "id": "u1", "role": "member" }))).unwrap()
}

fn payload_id(id: &str) -> Value {
    from_json_value(&(serde_json::json!({ "id": id }))).unwrap()
}

// EXEC-FIELD-2: the program step a viewer's trait sends to reads that viewer as `@user`.
#[test]
fn a_program_owned_step_reads_its_asker_as_user() {
    let (cache, kernel) = checking_kernel();
    let turn = kernel.host_turn(Some("s1"));
    turn.bind_test_identity(signed_in_member());
    let looked = turn.dispatch("Viewer", None, "LOOK", payload_id("t-other")).unwrap();
    let seen = looked.iter().flat_map(|(_, r)| r.effect_results.iter()).any(|er| {
        matches!(&er.effect, orbital_core_base::effect_types::Effect::Emit { event, .. } if event == "SEEN")
    });
    assert!(!seen, "the viewer cannot read another owner's team: {looked:?}");
    turn.dispatch("Viewer", None, "MADE", payload_id("t-own")).unwrap();
    assert!(cache.find("Invite", "m-t-own-u1").unwrap().is_some(), "the checking step read the asker as @user");
}

#[test]
fn a_hand_over_naming_a_row_the_asker_does_not_own_is_refused_by_the_checking_step() {
    let (cache, kernel) = checking_kernel();
    let turn = kernel.host_turn(Some("s1"));
    turn.bind_test_identity(signed_in_member());
    turn.dispatch("Viewer", None, "MADE", payload_id("t-other")).unwrap();
    assert!(cache.find("Invite", "m-t-other-u1").unwrap().is_none());
    assert!(cache.find("Invite", "m-t-other-anonymous").unwrap().is_none());
}

#[test]
fn control_a_dispatch_with_no_session_reads_the_anonymous_viewer_and_stays_scoped() {
    let (cache, kernel) = checking_kernel();
    kernel.program_turn().dispatch("Viewer", None, "MADE", payload_id("t-own")).unwrap();
    assert!(cache.find("Invite", "m-t-own-u1").unwrap().is_none());
    assert!(cache.find("Invite", "m-t-own-anonymous").unwrap().is_none());
}

/// `checking_schema` where `Claimer` answers with `CLAIM_DONE` and `Viewer` hears it as `DONE`, creating a `Team` named for
/// the `@user` its step read.
fn answering_schema() -> OrbitalSchema {
    let mut program = serde_json::to_value(checking_schema()).unwrap();
    let viewer = &mut program["orbitals"][0]["traits"][0];
    viewer["listens"] = serde_json::json!([{ "event": "CLAIM_DONE", "triggers": "DONE", "source": { "kind": "orbital", "orbital": "Jobs", "trait": "Claimer" } }]);
    viewer["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "DONE",
        "effects": [["persist", "create", "Team", { "id": ["str/concat", "heard-", "@user.id"], "ownerId": "@user.id" }]] }));
    let claimer = &mut program["orbitals"][1]["traits"][0];
    claimer["emits"] = serde_json::json!([{ "event": "CLAIM_DONE", "scope": "external" }]);
    claimer["stateMachine"]["transitions"][1]["effects"].as_array_mut().unwrap().push(serde_json::json!(["emit", "CLAIM_DONE", { "teamId": ["object/get", "@payload.data", "id"] }]));
    from_json_value(&program).unwrap()
}

// The answer a program-session step emits is heard inside that step's own run: the listener steps there, with the asker as
// `@user`, so the asking client learns the outcome from the run's emitted events.
#[test]
fn a_program_session_steps_answer_is_heard_in_its_own_run_with_the_asker_as_user() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(answering_schema()).unwrap();
    cache.write("Team", "t-own", &from_json_value(&(serde_json::json!({ "id": "t-own", "ownerId": "u1" }))).unwrap()).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    turn.bind_test_identity(signed_in_member());
    let outcomes = turn.dispatch("Viewer", None, "MADE", payload_id("t-own")).unwrap();
    let ran: Vec<&str> = outcomes.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(ran, ["Viewer", "Claimer", "Claimer", "Viewer"], "{outcomes:?}");
    assert!(cache.find("Team", "heard-u1").unwrap().is_some(), "the listener read the asker as @user");
    assert!(cache.find("Team", "heard-anonymous").unwrap().is_none());
}

// The same checking step on a host that answers row asks itself (the served path): every step of the program seed, the
// ones after a suspended read included, is a program-session step that reads its asker.
#[test]
fn a_program_session_step_keeps_its_asker_and_its_standing_across_a_host_answered_read() {
    use crate::os_host::completion::{CompletionAnswerer, KernelCompletionSink, OsCompletionSink};
    use crate::resumable::BlockingHost;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::THREADS));
    kernel.register_schema(program_claimer(checking_schema())).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    host_rows.write("teams", "t-own", &from_json_value(&(serde_json::json!({ "id": "t-own", "ownerId": "u1" }))).unwrap()).unwrap();
    let answer: Arc<dyn CompletionAnswerer> = {
        let host_rows = Arc::clone(&host_rows);
        crate::os_host::completion::answers(move |_: &_, request: &crate::resumable::IoRequest| BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request))
    };
    let sink = Arc::new(KernelCompletionSink::new(Arc::clone(&kernel), answer, Arc::new(|_: &_, _: &str, _: &_, _: Option<&str>, _| {})));
    Arc::clone(&sink).attached();
    let turn = kernel.host_turn(Some("s1"));
    turn.bind_test_identity(signed_in_member());
    let made = payload_id("t-own");
    let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "Viewer".into(), event: "MADE".into() };
    let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| turn.start_dispatch("Viewer", None, "MADE", made, None, None));
    let outcomes = turn.post_dispatch(crate::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start), crate::kernel::viewer_dispatch::PostTo::Viewer).wait().unwrap();
    assert!(host_rows.find("invites", "m-t-own-u1").unwrap().is_some(), "the host keys the row by the store the ask names: {outcomes:?}");
}

// EXEC-IDENTITY-4: a client kernel renders before the server's first identity frame; when the mirrored identity
// changes, the renders that read `@user` repaint (owner ruling 2026-11-16, G-CROSS-639).
fn viewer_header_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Chrome", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Header", "linkedEntity": "Chrome", "dispatch": "client",
                  "config": { "viewer": { "type": "string", "default": "@user.name" } },
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", { "type": "typography", "content": "@config.viewer" }]] }] } },
                { "name": "Greeting", "linkedEntity": "Chrome", "dispatch": "client",
                  "config": { "who": { "type": "string", "default": ["default", "@user.name", "friend"] } },
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", { "type": "typography", "content": "@config.who" }]] }] } },
                { "name": "Plain", "linkedEntity": "Chrome", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", { "type": "typography", "content": "Welcome" }]] }] } }
            ]
        }, {
            "name": "People",
            "entity": { "name": "Person", "identity": true, "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
            "traits": []
        }]
    })))
    .unwrap()
}

fn mirrored(user: serde_json::Value) -> crate::effects::frame_delta::FrameIdentity {
    crate::effects::frame_delta::FrameIdentity { user: Some(from_json_value(&user).unwrap()) }
}

#[test]
fn a_render_that_reads_user_repaints_when_the_mirrored_identity_arrives() {
    let (kernel, _collector) = client_kernel_with(viewer_header_schema());
    kernel.program_turn().dispatch("Header", None, "INIT", Value::Null).unwrap();
    kernel.program_turn().dispatch("Plain", None, "INIT", Value::Null).unwrap();
    assert!(kernel.program_turn().rerender_stale().is_empty(), "nothing changed yet");
    kernel.program_turn().mirror_identity(&mirrored(serde_json::json!({ "id": "u1", "name": "Ada" })));
    let repainted = kernel.program_turn().rerender_stale();
    let names: Vec<&str> = repainted.iter().map(|r| r.trait_name.as_str()).collect();
    assert_eq!(names, ["Header"], "only the render that reads @user: {repainted:?}");
    let content = serde_json::to_value(&repainted[0].effects).unwrap();
    assert!(content.to_string().contains("Ada"), "{content}");
}

#[test]
fn control_the_same_identity_mirrored_again_repaints_nothing() {
    let (kernel, _collector) = client_kernel_with(viewer_header_schema());
    kernel.program_turn().dispatch("Header", None, "INIT", Value::Null).unwrap();
    kernel.program_turn().mirror_identity(&mirrored(serde_json::json!({ "id": "u1", "name": "Ada" })));
    assert_eq!(kernel.program_turn().rerender_stale().len(), 1);
    kernel.program_turn().mirror_identity(&mirrored(serde_json::json!({ "id": "u1", "name": "Ada" })));
    assert!(kernel.program_turn().rerender_stale().is_empty());
}

#[test]
fn a_render_whose_config_knob_is_an_expression_over_user_repaints_too() {
    let (kernel, _collector) = client_kernel_with(viewer_header_schema());
    kernel.program_turn().dispatch("Greeting", None, "INIT", Value::Null).unwrap();
    kernel.program_turn().mirror_identity(&mirrored(serde_json::json!({ "id": "u1", "name": "Ada" })));
    let repainted = kernel.program_turn().rerender_stale();
    assert_eq!(repainted.len(), 1, "{repainted:?}");
    assert!(serde_json::to_value(&repainted[0].effects).unwrap().to_string().contains("Ada"), "{repainted:?}");
}

fn note_row(title: &str) -> Value {
    let mut row = ValueMap::default();
    row.insert("id".into(), Value::string("n-1"));
    row.insert("title".into(), Value::string(title));
    Value::object(row)
}

fn host_wrote_note(success: bool, row: Value) -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        effect_results: Some(vec![crate::effects::response::ServerEffectResult {
            effect: crate::effects::response::ServerEffectKind::Persist,
            action: Some("update".into()),
            entity_type: Some("Note".into()),
            name: None,
            data: Some(row),
            success,
            denied: None,
            error: None,
            code: None,
            target: None,
            routed: None,
            persist_before: false,
        }]),
        ..Default::default()
    }
}

fn title_of(kernel: &RuntimeKernel) -> Option<Value> {
    kernel
        .entity_source()
        .find("Note", "n-1")
        .unwrap()
        .and_then(|row| row.as_object().and_then(|o| o.get("title").cloned()))
}

#[test]
fn a_host_write_of_a_row_the_browser_holds_replaces_the_browsers_copy() {
    let (kernel, _) = client_kernel_with(server_response_schema());
    kernel.entity_source().write("Note", "n-1", &note_row("Old")).unwrap();
    kernel.program_turn().apply_server_response(&host_wrote_note(true, note_row("New")), &HashSet::new()).unwrap();
    assert_eq!(title_of(&kernel), Some(Value::string("New")));
}

#[test]
fn control_a_failed_host_write_leaves_the_browsers_copy() {
    let (kernel, _) = client_kernel_with(server_response_schema());
    kernel.entity_source().write("Note", "n-1", &note_row("Old")).unwrap();
    kernel.program_turn().apply_server_response(&host_wrote_note(false, note_row("New")), &HashSet::new()).unwrap();
    assert_eq!(title_of(&kernel), Some(Value::string("Old")));
}

#[test]
fn control_a_host_write_of_an_entity_the_browser_holds_none_of_adds_nothing() {
    let (kernel, _) = client_kernel_with(server_response_schema());
    kernel.program_turn().apply_server_response(&host_wrote_note(true, note_row("New")), &HashSet::new()).unwrap();
    assert_eq!(title_of(&kernel), None);
}

/// The live timer of std-time-tracking: `Timer` (server, pure) stops and hands its row to `Form` (server), whose open
/// reads the store. `form_reads` false: nothing downstream needs the server.
fn server_seed_chain_schema(form_reads: bool) -> OrbitalSchema {
    let form_effects = if form_reads {
        serde_json::json!([["persist", "create", "Note", {}]])
    } else {
        serde_json::json!([])
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Timer",
                    "linkedEntity": "Note",
                    "stateMachine": {
                        "states": [{ "name": "running", "isInitial": true }, { "name": "idle" }],
                        "transitions": [
                            { "from": "running", "to": "running", "event": "INIT" },
                            { "from": "running", "to": "idle", "event": "STOP", "effects": [["emit", "STOPPED", {}]] }
                        ]
                    }
                },
                {
                    "name": "Form",
                    "linkedEntity": "Note",
                    "listens": [{ "event": "STOPPED", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Timer" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "open", "event": "OPEN", "effects": form_effects }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

/// EXEC-DIST-10 / EXEC-DIST-2: a server seed whose own step needs no server work still moves the host's copy of it. When a
/// listener it reaches needs the server, the leg replays the seed and the host cascades from it. A stateful host is
/// carried no states, so a leg addressed only to the listener left the host's `Timer` running, and every later answer
/// folded `running` back into the browser (std-time-tracking's live timer, G-CROSS-655).
#[test]
fn a_server_seed_whose_listener_needs_the_server_replays_the_seed_on_the_host() {
    let (kernel, _collector) = client_kernel_with(server_seed_chain_schema(true));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Timer", None, "STOP", Value::Null, Some("tab-1"))
        .unwrap();
    assert_eq!(
        leg_shapes(&dispatch.server_legs),
        vec![("STOP".to_string(), Some("Timer".to_string()), Some("Timer".to_string()))]
    );
}

#[test]
fn a_stateful_host_that_runs_the_leg_moves_its_copy_of_the_server_seed() {
    let schema = server_seed_chain_schema(true);
    let (client, _collector) = client_kernel_with(schema.clone());
    let dispatch = client.program_turn()
        .dispatch_with_server_leg("App", "Timer", None, "STOP", Value::Null, Some("tab-1"))
        .unwrap();
    let mut leg = dispatch.server_legs.first().expect("the server work leaves as a leg").clone();
    leg.traits = None;
    leg.entity_by_trait = None;
    let host = server_kernel_with(schema);
    let entity_id = host.program_turn().seed_carried_request(&leg);
    host.program_turn().dispatch(leg.target_trait.as_deref().unwrap(), entity_id.as_deref(), &leg.event, Value::Null).unwrap();
    assert_eq!(
        host.program_turn().get_state("Timer", entity_id.as_deref()).map(|s| s.current_state).as_deref(),
        Some("idle")
    );
}

#[test]
fn control_a_server_seed_with_no_server_work_downstream_still_posts_its_own_leg() {
    let (kernel, _collector) = client_kernel_with(server_seed_chain_schema(false));
    let dispatch = kernel.program_turn()
        .dispatch_with_server_leg("App", "Timer", None, "STOP", Value::Null, Some("tab-1"))
        .unwrap();
    assert_eq!(
        leg_shapes(&dispatch.server_legs),
        vec![("STOP".to_string(), Some("Timer".to_string()), Some("Timer".to_string()))]
    );
    assert!(dispatch.stateful_leg.is_none(), "the seed's own leg is the host's replay");
}

/// EXEC-FIELD-1: a host's dispatch into a `boot` trait is not the program's own work, even with no viewer session.
#[test]
fn a_host_dispatch_to_a_boot_trait_is_not_a_program_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema()).unwrap();
    kernel.program_turn().dispatch("Claimer", None, "CLAIMED", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_none(), "a host dispatch created a server-created row");
}

#[test]
fn control_a_host_dispatch_to_a_boot_trait_stating_program_is_a_program_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema_owned("program", Some("boot"))).unwrap();
    kernel.program_turn().dispatch("Claimer", None, "CLAIMED", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_some(), "the trait states the program, so its step created it");
}

#[test]
fn control_a_viewer_sessions_own_dispatch_to_a_boot_trait_is_not_a_program_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema()).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Claimer", None, "CLAIMED", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_none(), "a session's own dispatch of a boot trait stays a viewer step (EXEC-FIELD-3)");
}

#[test]
fn control_a_signed_in_program_session_dispatch_to_a_boot_trait_keeps_its_viewer() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema()).unwrap();
    kernel.program_turn().bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::string("u1")), ("role".into(), Value::string("member"))])));
    kernel.program_turn().dispatch("Claimer", None, "CLAIMED", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_none(), "a signed-in program session acts as its viewer, so its create needs a program step");
}

/// `Finder.SEARCH` moves to `loading` and emits `LOADED`, which `Finder`'s own `loading` arm handles: one step and its
/// own follow-up. `protocol` is where `Finder` is mounted: `boot` makes it program-wide.
fn own_followup_schema(protocol: Option<&str>) -> OrbitalSchema {
    let mut page = serde_json::json!({ "name": "Bg", "path": "/find", "traits": [{ "ref": "Finder" }] });
    if let Some(protocol) = protocol {
        page["protocol"] = serde_json::json!(protocol);
        page["path"] = serde_json::json!("");
    }
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Jobs",
            "entity": { "name": "Hit", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Finder", "linkedEntity": "Hit",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "loading" }, { "name": "done" }],
                    "events": [{ "key": "SEARCH", "name": "Search", "input": true }, { "key": "LOADED", "name": "Loaded" }],
                    "transitions": [
                        { "from": "idle", "to": "loading", "event": "SEARCH", "effects": [["emit", "LOADED", {}]] },
                        { "from": "loading", "to": "done", "event": "LOADED", "effects": [] }] }
            }],
            "pages": [page]
        }]
    })))
    .unwrap()
}

fn own_followup_of(protocol: Option<&str>) -> Vec<(String, ProcessEventResult)> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(own_followup_schema(protocol)).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Finder", None, "SEARCH", Value::Null).unwrap()
}

/// G-CROSS-1084: a viewer's own dispatch of a boot trait stays a viewer step (EXEC-FIELD-3), so the follow-up that step
/// emits to its own arm is that same instance's, not the program session's: the step's `LOADED` reaches `loading`.
#[test]
fn a_viewer_step_on_a_boot_trait_hands_its_own_followup_to_the_same_instance() {
    let outcomes = own_followup_of(Some("boot"));
    let loaded = outcomes.iter().find(|(t, r)| t == "Finder" && r.event.as_deref() == Some("LOADED"));
    assert!(
        loaded.is_some_and(|(_, r)| r.executed && r.previous_state == "loading" && r.new_state == "done"),
        "the step's own LOADED went to another instance of Finder: {:?}",
        outcomes.iter().map(|(t, r)| (t.clone(), r.event.clone(), r.executed, r.previous_state.clone(), r.new_state.clone())).collect::<Vec<_>>()
    );
}

#[test]
fn control_a_session_trait_hands_its_own_followup_to_the_same_instance() {
    let outcomes = own_followup_of(None);
    let loaded = outcomes.iter().find(|(t, r)| t == "Finder" && r.event.as_deref() == Some("LOADED"));
    assert!(loaded.is_some_and(|(_, r)| r.executed && r.new_state == "done"), "{outcomes:?}");
}

/// A boot-only `Picker` whose `GO` sets `@entity.x` from the payload and fetches a `Note`; the fetch's success `GOT` writes a
/// `Note` named by what `@entity.x` holds.
fn boot_set_then_fetch_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Jobs",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "create_policy": true, "read_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "x", "type": "string" }] },
            "traits": [{
                "name": "Picker", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "GO", "name": "Go", "input": true }, { "key": "GOT", "name": "Got" }, { "key": "MISSED", "name": "Missed" }],
                    "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.x", "@payload.v"], ["fetch", "Note", { "id": "seed", "emit": { "success": "GOT", "failure": "MISSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "GOT", "effects": [["persist", "create", "Note", { "id": ["str/concat", "saw-", "@entity.x"], "x": "@entity.x" }]] }] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Picker" }] }]
        }]
    })))
    .unwrap()
}

/// EXEC-DIST-9 (G-ORBITAL-CORE-236): a viewer's own dispatch of a boot trait is a viewer step on that session's instance, and
/// the completion of its own ask stays with that instance, so the continuation reads what the step set.
#[test]
fn a_boot_traits_set_is_seen_by_the_continuation_of_its_own_fetch() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(boot_set_then_fetch_schema()).unwrap();
    cache.write("Note", "seed", &from_json_value(&(serde_json::json!({ "id": "seed", "x": "" }))).unwrap()).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    for v in ["first", "second"] {
        turn.dispatch("Picker", None, "GO", from_json_value(&(serde_json::json!({ "v": v }))).unwrap()).unwrap();
        assert!(cache.find("Note", &format!("saw-{v}")).unwrap().is_some(), "the continuation of the fetch did not read the `set` of `{v}`");
    }
}

/// `server_create_schema` whose boot trait `Claimer` creates its row from INIT, the lifecycle event a host start mounts.
fn boot_init_create_schema() -> OrbitalSchema {
    let mut json = serde_json::to_value(server_create_schema()).unwrap();
    json["orbitals"][1]["traits"][0]["stateMachine"]["transitions"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": [["persist", "create", "Invite", { "id": "i-boot", "name": "Ada" }]] }));
    from_json_value(&json).unwrap()
}

fn boot_init_kernel() -> (Arc<RuntimeKernel>, Arc<InMemoryEntityCache>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(boot_init_create_schema()).unwrap();
    (kernel, cache)
}

/// EXEC-ENDPOINT-3 + EXEC-FIELD-1 (G-CROSS-987): a host starts its boot traits with a mount and no viewer, so that INIT is
/// the program acting.
#[test]
fn a_host_starts_boot_mount_in_the_signed_out_program_session_is_a_program_step() {
    let (kernel, cache) = boot_init_kernel();
    let seeds = kernel.program_turn().boot_mounts(orbital_core_base::protocols::ProtocolSide::Server);
    kernel.program_turn().dispatch_route_mount(None, &seeds, None, Value::Null).unwrap();
    assert!(cache.find("Invite", "i-boot").unwrap().is_some(), "the boot mount's INIT created the server-created row");
}

#[test]
fn control_a_viewer_sessions_mount_of_a_boot_trait_is_not_a_program_step() {
    let (kernel, cache) = boot_init_kernel();
    let seeds = kernel.program_turn().boot_mounts(orbital_core_base::protocols::ProtocolSide::Server);
    kernel.host_turn(Some("s1")).dispatch_route_mount(None, &seeds, None, Value::Null).unwrap();
    assert!(cache.find("Invite", "i-boot").unwrap().is_none(), "a viewer's own mount stays a viewer step (EXEC-FIELD-3)");
}

#[test]
fn control_a_signed_in_program_sessions_boot_mount_keeps_its_viewer() {
    let (kernel, cache) = boot_init_kernel();
    let seeds = kernel.program_turn().boot_mounts(orbital_core_base::protocols::ProtocolSide::Server);
    kernel.program_turn().bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::string("u1")), ("role".into(), Value::string("member"))])));
    kernel.program_turn().dispatch_route_mount(None, &seeds, None, Value::Null).unwrap();
    assert!(cache.find("Invite", "i-boot").unwrap().is_none(), "a signed-in program session acts as its viewer");
}

/// `server_create_schema` with `Claimer` mounted on `pages`: an http endpoint alone, or that endpoint and a route.
fn endpoint_create_schema(also_on_a_route: bool) -> OrbitalSchema {
    let mut json = serde_json::to_value(server_create_schema()).unwrap();
    let mut pages = vec![serde_json::json!({ "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "Claimer" }] })];
    if also_on_a_route {
        pages.push(serde_json::json!({ "name": "Jobs", "path": "/jobs", "traits": [{ "ref": "Claimer" }] }));
    }
    json["orbitals"][1]["pages"] = serde_json::Value::Array(pages);
    from_json_value(&json).unwrap()
}

/// EXEC-FIELD-2: a trait a caller reaches through an http endpoint has no program authority of its own.
#[test]
fn a_viewer_sessions_dispatch_to_an_http_endpoint_trait_is_not_a_program_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(endpoint_create_schema(false)).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Claimer", None, "CLAIMED", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_none(), "the endpoint trait's step created a server-created row");
}

#[test]
fn control_an_endpoint_trait_sending_to_a_program_trait_creates_the_row() {
    let mut json = serde_json::to_value(server_create_schema_owned("program", Some("boot"))).unwrap();
    json["orbitals"][0]["pages"] = serde_json::json!([{ "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "Viewer" }] }]);
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(from_json_value(&json).unwrap()).unwrap();
    kernel.host_turn(Some("s1")).dispatch("Viewer", None, "ASK", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_some(), "the program trait it sent to created the row");
}

#[test]
fn control_an_endpoint_trait_a_route_also_mounts_is_not_a_program_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(endpoint_create_schema(true)).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Claimer", None, "CLAIMED", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-program").unwrap().is_none(), "a trait a viewer's page mounts stays a viewer step");
}

#[test]
fn control_a_program_session_dispatch_to_a_page_trait_is_not_a_program_step() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(server_create_schema()).unwrap();
    kernel.program_turn().dispatch("Viewer", None, "TRY", Value::Null).unwrap();
    assert!(cache.find("Invite", "i-viewer").unwrap().is_none(), "a route trait's create still needs a program-session step");
}

/// G-CROSS-408: a launchpad `Tab` (`[client]`) emits `OPENED` inside a `when`; `Catalog` (`[client]`) routes it.
fn client_emit_inside_when_schema(condition: serde_json::Value, top_level: bool) -> OrbitalSchema {
    let emit = serde_json::json!(["emit", "OPENED", {}]);
    let effects = if top_level {
        serde_json::json!([emit])
    } else {
        serde_json::json!([["when", condition, emit]])
    };
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Tab",
                    "dispatch": "client",
                    "emits": [{ "event": "OPENED", "scope": "external" }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "idle", "event": "TAB_OPEN", "effects": effects }
                        ]
                    }
                },
                {
                    "name": "Catalog",
                    "dispatch": "client",
                    "listens": [{ "event": "OPENED", "triggers": "CATALOG_LOAD", "source": { "kind": "trait", "trait": "Tab" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "loading" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "loading", "event": "CATALOG_LOAD" }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn catalog_state_after_tab_open(schema: OrbitalSchema) -> String {
    let (kernel, _collector) = client_kernel_with(schema);
    kernel.program_turn().dispatch("Tab", None, "INIT", Value::Null).unwrap();
    kernel.program_turn().dispatch("Catalog", None, "INIT", Value::Null).unwrap();
    kernel
        .program_turn()
        .dispatch_with_server_leg("App", "Tab", None, "TAB_OPEN", Value::Null, Some("tab-1"))
        .unwrap();
    kernel.program_turn().get_state("Catalog", None).unwrap().current_state
}

#[test]
fn a_client_only_emit_inside_a_true_when_reaches_the_routed_sibling() {
    let state = catalog_state_after_tab_open(client_emit_inside_when_schema(serde_json::json!(["=", 1, 1]), false));
    assert_eq!(state, "loading");
}

#[test]
fn control_a_client_only_emit_inside_a_false_when_is_not_delivered() {
    let state = catalog_state_after_tab_open(client_emit_inside_when_schema(serde_json::json!(["=", 1, 2]), false));
    assert_eq!(state, "idle");
}

#[test]
fn control_a_client_only_top_level_emit_reaches_the_routed_sibling() {
    let state = catalog_state_after_tab_open(client_emit_inside_when_schema(serde_json::json!(true), true));
    assert_eq!(state, "loading");
}

fn config_named_emit_schema(emit_name: &str, declared: &str) -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "View", "dispatch": "client", "linkedEntity": "Note",
                  "config": { "onPick": { "type": "event", "default": "OPEN_ROW" } },
                  "emits": [{ "event": declared, "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "PICK", "effects": [["emit", emit_name, { "id": "@payload.id" }]] }] } },
                { "name": "Drawer", "dispatch": "client", "linkedEntity": "Note",
                  "listens": [{ "event": "OPEN_ROW", "triggers": "VIEW", "source": { "kind": "trait", "trait": "View" } }],
                  "stateMachine": {
                    "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                    "transitions": [{ "from": "closed", "to": "open", "event": "VIEW" }] } }
            ]
        }]
    })))
    .unwrap()
}

/// G-BEHAVIORS-321: a client view's emit named by its config reaches a client listener in the same browser.
#[test]
fn a_config_named_emit_reaches_a_client_listener() {
    let (kernel, _collector) = client_kernel_with(config_named_emit_schema("@config.onPick", "@config.onPick"));
    kernel
        .program_turn()
        .dispatch_with_server_leg("App", "View", None, "PICK", from_json_value::<Value>(&serde_json::json!({ "id": "r1" })).unwrap(), None)
        .unwrap();
    assert_eq!(kernel.program_turn().get_state("Drawer", None).unwrap().current_state, "open");
}

#[test]
fn control_a_static_emit_reaches_a_client_listener() {
    let (kernel, _collector) = client_kernel_with(config_named_emit_schema("OPEN_ROW", "OPEN_ROW"));
    kernel
        .program_turn()
        .dispatch_with_server_leg("App", "View", None, "PICK", from_json_value::<Value>(&serde_json::json!({ "id": "r1" })).unwrap(), None)
        .unwrap();
    assert_eq!(kernel.program_turn().get_state("Drawer", None).unwrap().current_state, "open");
}

/// G-BEHAVIORS-321: on the server, a client view's config-named emit reaches the server-run listener.
#[test]
fn a_config_named_emit_reaches_a_server_listener() {
    let kernel = server_kernel_with(config_named_emit_schema("@config.onPick", "@config.onPick"));
    kernel
        .program_turn()
        .dispatch("View", None, "PICK", from_json_value::<Value>(&serde_json::json!({ "id": "r1" })).unwrap())
        .unwrap();
    assert_eq!(kernel.program_turn().get_state("Drawer", None).unwrap().current_state, "open");
}

#[test]
fn control_a_static_emit_reaches_a_server_listener() {
    let kernel = server_kernel_with(config_named_emit_schema("OPEN_ROW", "OPEN_ROW"));
    kernel
        .program_turn()
        .dispatch("View", None, "PICK", from_json_value::<Value>(&serde_json::json!({ "id": "r1" })).unwrap())
        .unwrap();
    assert_eq!(kernel.program_turn().get_state("Drawer", None).unwrap().current_state, "open");
}

fn config_named_emit_to_server_schema(emit_name: &str) -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "View", "dispatch": "client", "linkedEntity": "Note",
                  "config": { "onPick": { "type": "event", "default": "OPEN_ROW" } },
                  "emits": [{ "event": "@config.onPick", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "PICK", "effects": [["emit", emit_name, { "id": "@payload.id" }]] }] } },
                { "name": "Drawer", "linkedEntity": "Note",
                  "listens": [{ "event": "OPEN_ROW", "triggers": "VIEW", "source": { "kind": "trait", "trait": "View" } }],
                  "stateMachine": {
                    "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                    "transitions": [{ "from": "closed", "to": "open", "event": "VIEW", "effects": [["persist", "create", "Note", {}]] }] } }
            ]
        }]
    })))
    .unwrap()
}

fn server_legs_after_pick(emit_name: &str) -> Vec<(Option<String>, String)> {
    let (kernel, _collector) = client_kernel_with(config_named_emit_to_server_schema(emit_name));
    let dispatch = kernel
        .program_turn()
        .dispatch_with_server_leg("App", "View", None, "PICK", from_json_value::<Value>(&serde_json::json!({ "id": "r1" })).unwrap(), None)
        .unwrap();
    dispatch.server_legs.iter().map(|leg| (leg.target_trait.clone(), leg.event.clone())).collect()
}

/// G-BEHAVIORS-321: a client view's config-named emit is posted to the server-run listener, as a static one is.
#[test]
fn a_config_named_emit_posts_a_leg_to_a_server_listener() {
    assert_eq!(server_legs_after_pick("@config.onPick"), server_legs_after_pick("OPEN_ROW"));
    assert!(!server_legs_after_pick("OPEN_ROW").is_empty());
}

/// Ui and Other each bump on BUMP; K, the program's dispatch kernel, hands each event to a `kernel/submit "self"` commit.
fn self_stepping_schema() -> OrbitalSchema {
    let bumper = |name: &str| {
        serde_json::json!({ "name": name, "linkedEntity": "Cell", "dispatch": "client", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "bumped" }],
            "events": [{ "key": "BUMP", "name": "Bump" }],
            "transitions": [{ "from": "idle", "to": "bumped", "event": "BUMP" }] } })
    };
    from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "dispatchKernel": { "trait": "K", "mount": ["K"] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "last", "type": "string" }] },
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
            "traits": [bumper("Ui"), bumper("Other"),
                { "name": "K", "linkedEntity": "Cell", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Init" }, { "key": "KERNEL_DISPATCH", "name": "Kernel dispatch", "payloadSchema": [{ "name": "trait", "type": "string", "required": true }, { "name": "event", "type": "string", "required": true }, { "name": "payload", "type": "object" }] }, { "key": "KEPT", "name": "Kept" }],
                    "transitions": [
                        { "from": "ready", "to": "ready", "event": "INIT" },
                        { "from": "ready", "to": "ready", "event": "KERNEL_DISPATCH", "effects": [
                            ["kernel/submit", "self", [{ "commit": { "trait": "@payload.trait", "event": "@payload.event", "payload": {} } }], { "emit": { "success": "KEPT" } }]] },
                        { "from": "ready", "to": "ready", "event": "KEPT", "effects": [["set", "@entity.last", ["json/stringify", "@payload.value.answers.0"]]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Ui" }, { "ref": "Other" }] }] }]
    }))
    .unwrap()
}

fn stepped_traits(outcomes: &[(String, ProcessEventResult)]) -> Vec<&str> {
    outcomes.iter().map(|(name, _)| name.as_str()).collect()
}

#[test]
fn a_client_dispatchs_self_steps_are_collected_on_its_own_run() {
    let (kernel, _collector) = client_kernel_with(self_stepping_schema());
    let dispatch = kernel.program_turn().dispatch_with_server_leg("Main", "Ui", None, "BUMP", Value::Null, None).unwrap();
    assert_eq!(stepped_traits(&dispatch.outcomes), vec!["Ui"]);
}

#[test]
fn two_client_dispatches_never_read_each_others_outcomes() {
    let (kernel, _collector) = client_kernel_with(self_stepping_schema());
    let answered: Vec<_> = ["Ui", "Other"]
        .into_iter()
        .map(|name| {
            let (sent, answer) = std::sync::mpsc::channel();
            kernel.dispatch_with_server_leg_later(super::ClientFire { orbital: "Main", trait_name: name, entity_id: None, event: "BUMP", payload: Value::Null, client_id: None, op: None }, Box::new(move |ran| {
                let _ = sent.send(ran);
            }));
            (name, answer)
        })
        .collect();
    // Both are posted before either runs; a send only enqueues on the calling-thread scheduler (EXEC-CONC-2).
    kernel.settle_host_work();
    for (name, answer) in answered {
        let dispatch = answer.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(stepped_traits(&dispatch.outcomes), vec![name]);
    }
}

#[test]
fn control_a_self_step_outside_a_client_dispatch_is_refused() {
    let (kernel, _collector) = client_kernel_with(self_stepping_schema());
    let request = from_json_value::<Value>(&serde_json::json!({ "trait": "Ui", "event": "BUMP" })).unwrap();
    kernel.program_turn().dispatch("K", None, "KERNEL_DISPATCH", request).unwrap();
    let kept = format!("{:?}", kernel.program_turn().snapshot_trait("K", None).entity);
    assert!(kept.contains("runs only inside a client dispatch"), "{kept}");
    // A refused step steps nothing, so Ui's row is never created: it holds no state at all.
    assert_eq!(kernel.program_turn().get_state("Ui", None).map(|state| state.current_state), None);
}

fn guarded_kernel(access: serde_json::Value, cache: Arc<InMemoryEntityCache>) -> Arc<RuntimeKernel> {
    let mut entity = serde_json::json!({ "name": "Note", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }] });
    entity.as_object_mut().unwrap().extend(access.as_object().unwrap().clone());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    let schema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Notes",
            "entity": entity,
            "traits": [
                { "name": "Writer", "linkedEntity": "Note", "emits": [{ "event": "SAVED", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                { "name": "Shown", "linkedEntity": "Note", "dispatch": "client",
                  "listens": [{ "event": "SAVED", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Writer" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SHOW" }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }] }]
        }]
    }))
    .unwrap();
    kernel.register_schema(schema).unwrap();
    kernel
}

/// `plain` judges true; any other kind answers that text, which is no verdict.
fn judges_plain_rows_only() -> serde_json::Value {
    serde_json::json!({ "read_policy": ["if", ["=", "@entity.kind", "plain"], true, "@entity.kind"] })
}

fn note_of(kind: &str) -> Value {
    Value::object(ValueMap::from_iter([("id".into(), Value::from("n1")), ("kind".into(), Value::from(kind))]))
}

fn note_item(payload: Value, persist_before: Option<bool>) -> crate::effects::LiveBroadcastItem {
    crate::effects::LiveBroadcastItem {
        event: "SAVED".to_string(),
        payload: Some(payload),
        source: orbital_core_base::bus_event::BusEventSource { orbital: Some("Notes".to_string()), persist_before, ..orbital_core_base::bus_event::BusEventSource::from_trait("Writer") },
        origin_client_id: None,
        target: crate::effects::LiveTarget::Peers,
        dispatch: None,
        ran_as_ref: None,
        op: None,
    }
}

fn note_rows(mut item: crate::effects::LiveBroadcastItem) -> crate::effects::LiveBroadcastItem {
    item.source.rows = Some(orbital_core_base::bus_event::RowTag::Entity("Note".into()));
    item
}

/// (whether the row of a `Note` item reaches the listening peer `tab-a`, whose item always arrives; whether an
/// anonymous stream, which names no route, receives any item).
fn pushed_to_a_peer(access: serde_json::Value) -> (bool, bool) {
    let kernel = guarded_kernel(access, Arc::new(InMemoryEntityCache::new()));
    kernel.mount_client("tab-a", "Notes", ["Shown"]);
    let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
    let mut anonymous = kernel.open_anonymous_live_stream();
    assert_eq!(kernel.live_publish(&note_rows(note_item(note_of("plain"), None))), ["tab-a"]);
    let named = stream.next(&kernel).unwrap().expect("the item arrives").item.payload.is_some();
    let unnamed = anonymous.next(&kernel).unwrap().is_some();
    (named, unnamed)
}

fn pushed_from(emitter: Option<&str>) -> (bool, bool) {
    let kernel = guarded_kernel(serde_json::json!({ "read_policy": true }), Arc::new(InMemoryEntityCache::new()));
    kernel.mount_client("tab-a", "Notes", ["Shown"]);
    let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
    let mut anonymous = kernel.open_anonymous_live_stream();
    let mut item = note_item(note_of("plain"), None);
    item.source.r#trait = emitter.map(str::to_string);
    assert_eq!(kernel.live_publish(&item), ["tab-a"], "the host is told to read the stream");
    (stream.next(&kernel).is_err(), anonymous.next(&kernel).is_err())
}

/// EXEC-FETCH-4a: the live-push door.
#[test]
fn a_live_item_of_an_unknown_trait_is_a_reported_fault_not_a_delivery() {
    assert_eq!(pushed_from(Some("Ghost")), (true, true));
}

#[test]
fn a_live_item_that_names_no_trait_is_a_reported_fault_not_a_delivery() {
    assert_eq!(pushed_from(None), (true, true));
}

#[test]
fn control_a_live_item_of_a_resolved_trait_is_delivered() {
    assert_eq!(pushed_from(Some("Writer")), (false, false));
}

#[test]
fn a_live_push_of_a_read_none_row_reaches_no_peer() {
    assert_eq!(pushed_to_a_peer(serde_json::json!({ "access_waivers": { "read": "only the program reads it" } })), (false, false));
}

#[test]
fn a_live_push_of_a_row_with_no_read_rule_reaches_no_peer() {
    assert_eq!(pushed_to_a_peer(serde_json::json!({})), (false, false));
}

/// EXEC-FETCH-4a: the live-push door.
#[test]
fn a_read_server_row_is_never_pushed_to_a_client() {
    assert_eq!(pushed_to_a_peer(serde_json::json!({ "access_waivers": { "read_server": "read before a viewer exists" } })), (false, false));
}

#[test]
fn control_a_live_push_of_an_admitted_row_reaches_a_listening_peer_and_no_anonymous_stream() {
    assert_eq!(pushed_to_a_peer(serde_json::json!({ "read_policy": true })), (true, false));
}

#[test]
fn read_rows_of_a_refused_entity_is_refused() {
    let kernel = guarded_kernel(serde_json::json!({ "access_waivers": { "read": "only the program reads it" } }), Arc::new(InMemoryEntityCache::new()));
    let rows: [orbital_core_base::value::Value; 1] = [from_json_value(&serde_json::json!({ "id": "n1" })).expect("a row")];
    let refused = kernel.read_rows_through(&*kernel.io, "Note", &rows, None, None, None).unwrap_err();
    assert!(refused.contains("@read none"), "{refused}");
}

#[test]
fn control_read_rows_of_an_admitted_entity_answers_the_rows() {
    let kernel = guarded_kernel(serde_json::json!({ "read_policy": true }), Arc::new(InMemoryEntityCache::new()));
    let rows: [orbital_core_base::value::Value; 1] = [from_json_value(&serde_json::json!({ "id": "n1" })).expect("a row")];
    assert_eq!(kernel.read_rows_through(&*kernel.io, "Note", &rows, None, None, None).unwrap(), serde_json::json!([{ "id": "n1" }]));
}

/// `read_rows_through` under a `@read` that answers no verdict for `odd` and false otherwise.
fn read_rows_judged(kind: &str) -> Result<serde_json::Value, String> {
    let policy = serde_json::json!({ "read_policy": ["if", ["=", "@entity.kind", "odd"], "@entity.kind", false] });
    let kernel = guarded_kernel(policy, Arc::new(InMemoryEntityCache::new()));
    kernel.read_rows_through(&*kernel.io, "Note", &[note_of(kind)], None, None, None)
}

#[test]
fn read_rows_with_a_row_the_policy_cannot_judge_fails() {
    let read = read_rows_judged("odd");
    assert!(read.as_ref().is_err_and(|e| e.contains("@Read failed")), "{read:?}");
}

#[test]
fn control_read_rows_omits_a_row_the_policy_judges_hidden() {
    assert_eq!(read_rows_judged("plain").unwrap(), serde_json::json!([]));
}

fn fetched_notes(kind: &str) -> Result<usize, crate::effects::executor::FetchError> {
    let cache = Arc::new(InMemoryEntityCache::new());
    cache.create("Note", &note_of(kind)).unwrap();
    let kernel = guarded_kernel(judges_plain_rows_only(), cache);
    let query = crate::effects::executor::FetchQuery { id: None, filter: None, limit: None, offset: None, include: None };
    crate::effects::executor::FetchHandler::fetch(&*kernel.rows, "Note", query, &BindingContext::new()).map(|page| page.rows.len())
}

#[test]
fn a_fetch_with_a_row_the_policy_cannot_judge_fails() {
    let fetched = fetched_notes("odd");
    assert!(matches!(fetched, Err(crate::effects::executor::FetchError::Unevaluated(_))), "{fetched:?}");
}

#[test]
fn control_a_fetch_of_a_judged_row_answers_it() {
    assert_eq!(fetched_notes("plain").unwrap(), 1);
}

fn pushed_before_item(old_kind: &str) -> Result<bool, KernelError> {
    let kernel = guarded_kernel(judges_plain_rows_only(), Arc::new(InMemoryEntityCache::new()));
    kernel.mount_client("tab-a", "Notes", ["Shown"]);
    let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
    let envelope = Value::object(ValueMap::from_iter([("data".into(), note_of("plain")), ("before".into(), note_of(old_kind))]));
    assert_eq!(kernel.live_publish(&note_rows(note_item(envelope, Some(true)))), ["tab-a"], "the host is told to read the stream");
    stream.next(&kernel).map(|frame| frame.is_some())
}

#[test]
fn a_before_item_whose_old_row_cannot_be_judged_is_not_delivered() {
    assert!(pushed_before_item("odd").is_err());
}

#[test]
fn control_a_before_item_with_a_judged_old_row_is_delivered() {
    assert!(pushed_before_item("plain").unwrap());
}

/// `Writer` (bound to the open `Desk`) writes and reads rows of other entities; `Keeper` is bound to the owner-read
/// `Secret`. The rows `r1` (`Secret` of `bo`), `v1` (`@read server`) and `o1` (open) are stored.
fn vault_kernel() -> Arc<RuntimeKernel> {
    let saved = serde_json::json!({ "emit": { "success": "SAVED" } });
    let before = serde_json::json!({ "emit": { "success": "SAVED" }, "before": true });
    let arm = |event: &str, effect: serde_json::Value| serde_json::json!({ "from": "idle", "to": "idle", "event": event, "effects": [effect] });
    let fields = serde_json::json!([{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }]);
    let entity = |name: &str, read: serde_json::Value, waivers: serde_json::Value| serde_json::json!({ "name": name, "persistence": "persistent", "read_policy": read,
        "access_waivers": waivers, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": fields });
    let schema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": entity("Desk", serde_json::json!(true), serde_json::Value::Null),
            "auxiliaryEntities": [
                entity("Secret", serde_json::json!(["=", "@entity.owner", "@user.id"]), serde_json::Value::Null),
                entity("Vault", serde_json::Value::Null, serde_json::json!({ "read_server": "read by the server's traits" })),
                entity("Open", serde_json::json!(true), serde_json::Value::Null),
                entity("Broken", serde_json::json!(["+", 1, 1]), serde_json::Value::Null)
            ],
            "traits": [
                { "name": "Writer", "linkedEntity": "Desk",
                  "emits": [{ "event": "SAVED", "scope": "external" }, { "event": "BATCHED", "scope": "external" },
                      { "event": "SEALED_READ", "scope": "external", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "Vault" }] },
                      { "event": "OPEN_READ", "scope": "external", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "Open" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      arm("SAVE", serde_json::json!(["persist", "create", "Secret", { "id": "s-bo", "owner": "bo" }, saved])),
                      arm("CHANGE", serde_json::json!(["persist", "update", "Secret", { "id": "r1", "owner": "ana" }, before])),
                      arm("DROP", serde_json::json!(["persist", "delete", "Secret", "r1", saved])),
                      arm("BREAK", serde_json::json!(["persist", "create", "Broken", { "id": "b1", "owner": "bo" }, saved])),
                      arm("BATCH", serde_json::json!(["persist", "batch", [["create", "Secret", { "id": "batch-ana", "owner": "ana" }], ["create", "Secret", { "id": "batch-bo", "owner": "bo" }]], { "emit": { "success": "BATCHED" } }])),
                      arm("READ_SEALED", serde_json::json!(["fetch", "Vault", { "emit": { "success": "SEALED_READ" } }])),
                      arm("READ_OPEN", serde_json::json!(["fetch", "Open", { "emit": { "success": "OPEN_READ" } }]))
                  ] } },
                { "name": "Keeper", "linkedEntity": "Secret",
                  "emits": [{ "event": "SAVED", "scope": "external" }, { "event": "SAID", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      arm("KEEP", serde_json::json!(["persist", "create", "Desk", { "id": "desk-bo", "owner": "bo" }, saved])),
                      arm("SAY", serde_json::json!(["emit", "SAID", { "text": "hello", "owner": "bo" }]))
                  ] } },
                { "name": "Teller", "linkedEntity": "Vault",
                  "emits": [{ "event": "TOLD", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      arm("TELL", serde_json::json!(["emit", "TOLD", { "text": "hello" }]))
                  ] } },
                { "name": "Hearer", "linkedEntity": "Desk", "dispatch": "client",
                  "listens": [
                      { "event": "TOLD", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Teller" } },
                      { "event": "SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Writer" } },
                      { "event": "SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Keeper" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Hearer" }] }]
        }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    for (entity, id) in [("Secret", "r1"), ("Vault", "vault-row"), ("Open", "open-row")] {
        cache.create(entity, &Value::object(ValueMap::from_iter([("id".into(), Value::from(id)), ("owner".into(), Value::from("bo"))]))).unwrap();
    }
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

/// What `viewer`'s own step of `event` answers: in process, and as the viewer receives it.
fn answered(viewer: &str, trait_name: &str, event: &str) -> (EventResponse, Result<EventResponse, KernelError>) {
    let kernel = vault_kernel();
    kernel.host_turn(Some(viewer)).bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::from(viewer))])));
    let outcomes = kernel.host_turn(Some(viewer)).dispatch(trait_name, None, event, Value::Null).unwrap();
    let mut full = EventResponse::from_process_results(&outcomes, trait_name, event);
    kernel.stamp_emitted_sources(&mut full);
    let view = kernel.client_view_for(full.clone(), Some(viewer));
    (full, view)
}

fn text_of(response: &EventResponse) -> String {
    serde_json::to_string(response).unwrap()
}

fn payload_in(response: &EventResponse, event: &str) -> Option<serde_json::Value> {
    let emitted = response.emitted_events.iter().find(|e| e.event == event).unwrap_or_else(|| panic!("{event} is answered: {response:?}"));
    emitted.payload.as_ref().map(|payload| serde_json::to_value(payload).unwrap())
}

#[test]
fn a_writer_who_may_not_read_the_row_it_created_gets_success_without_it() {
    let (full, view) = answered("ana", "Writer", "SAVE");
    let view = view.unwrap();
    assert!(text_of(&full).contains("s-bo"), "in-process consumers keep the row");
    assert!(view.success);
    assert_eq!(payload_in(&view, "SAVED"), None);
    assert!(!text_of(&view).contains("s-bo"), "{}", text_of(&view));
}

#[test]
fn control_a_writer_who_may_read_the_row_it_created_gets_it() {
    let view = answered("bo", "Writer", "SAVE").1.unwrap();
    assert_eq!(payload_in(&view, "SAVED").unwrap()["id"], "s-bo");
    let results = view.effect_results.as_ref().expect("the persist is answered");
    assert!(results.iter().any(|r| r.entity_type.as_deref() == Some("Secret") && r.data.is_some()), "{results:?}");
}

/// The same step of `viewer`, as its direct response and as its dispatch stream carry it.
fn answered_and_streamed(viewer: &str, event: &str) -> (EventResponse, Vec<crate::effects::live_push::StreamItem>) {
    let kernel = vault_kernel();
    kernel.host_turn(Some(viewer)).bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::from(viewer))])));
    let outcomes = kernel.host_turn(Some(viewer)).dispatch("Writer", None, event, Value::Null).unwrap();
    let mut full = EventResponse::from_process_results(&outcomes, "Writer", event);
    kernel.stamp_emitted_sources(&mut full);
    let stream = kernel.request_stream_items(&outcomes, &full, Some(viewer), true);
    let view = kernel.client_view_for(full, Some(viewer)).unwrap();
    (view, stream)
}

fn payload_streamed(stream: &[crate::effects::live_push::StreamItem], event: &str) -> Option<serde_json::Value> {
    let emitted = stream
        .iter()
        .find_map(|item| match &item.payload {
            crate::effects::live_push::StreamItemPayload::Event(e) if e.event == event => Some(e),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{event} is streamed: {stream:?}"));
    emitted.payload.as_ref().map(|payload| serde_json::to_value(payload).unwrap())
}

#[test]
fn a_writers_dispatch_stream_carries_no_row_the_direct_response_withholds() {
    let (view, stream) = answered_and_streamed("ana", "SAVE");
    assert_eq!(payload_streamed(&stream, "SAVED"), None);
    assert_eq!(payload_streamed(&stream, "SAVED"), payload_in(&view, "SAVED"));

    let (view, stream) = answered_and_streamed("ana", "CHANGE");
    let payload = payload_streamed(&stream, "SAVED").unwrap();
    assert!(payload.get("before").is_none(), "{payload}");
    assert_eq!(Some(payload), payload_in(&view, "SAVED"));
}

#[test]
fn control_a_readers_dispatch_stream_and_direct_response_both_carry_the_row() {
    let (view, stream) = answered_and_streamed("bo", "SAVE");
    let payload = payload_streamed(&stream, "SAVED").unwrap();
    assert_eq!(payload["id"], "s-bo");
    assert_eq!(Some(payload), payload_in(&view, "SAVED"));
}

#[test]
fn a_refused_before_row_leaves_and_the_readable_written_row_stays() {
    let payload = payload_in(&answered("ana", "Writer", "CHANGE").1.unwrap(), "SAVED").unwrap();
    assert!(payload.get("before").is_none(), "{payload}");
    assert_eq!(payload["data"]["id"], "r1", "{payload}");
}

#[test]
fn control_a_readable_before_row_stays_and_the_refused_written_row_leaves() {
    let payload = payload_in(&answered("bo", "Writer", "CHANGE").1.unwrap(), "SAVED").unwrap();
    assert!(payload.get("data").is_none(), "{payload}");
    assert_eq!(payload["before"]["id"], "r1", "{payload}");
}

#[test]
fn a_delete_notice_is_withheld_from_a_viewer_who_could_not_read_the_row() {
    let (full, view) = answered("ana", "Writer", "DROP");
    let view = view.unwrap();
    assert!(text_of(&full).contains("deletedRef"));
    assert!(view.success);
    assert_eq!(payload_in(&view, "SAVED"), None);
}

#[test]
fn control_a_delete_notice_reaches_a_viewer_who_could_read_the_row() {
    let payload = payload_in(&answered("bo", "Writer", "DROP").1.unwrap(), "SAVED").unwrap();
    assert_eq!((&payload["id"], &payload["deleted"]), (&serde_json::json!("r1"), &serde_json::json!(true)), "{payload}");
}

#[test]
fn a_batch_answers_only_the_operations_its_writer_may_read() {
    let (full, view) = answered("ana", "Writer", "BATCH");
    let view = text_of(&view.unwrap());
    assert!(text_of(&full).contains("batch-bo"));
    assert!(!view.contains("batch-bo"), "{view}");
    assert!(view.contains("batch-ana"), "control: the writer's own operation: {view}");
}

#[test]
fn rows_a_server_step_fetched_under_read_server_do_not_reach_the_viewer_that_caused_it() {
    let (full, view) = answered("bo", "Writer", "READ_SEALED");
    let view = text_of(&view.unwrap());
    assert!(text_of(&full).contains("vault-row"), "the server trait reads them");
    assert!(!view.contains("vault-row"), "{view}");
}

#[test]
fn control_rows_a_server_step_fetched_of_an_open_entity_reach_the_viewer() {
    let view = text_of(&answered("ana", "Writer", "READ_OPEN").1.unwrap());
    assert!(view.contains("open-row"), "{view}");
}

#[test]
fn a_row_of_an_open_entity_written_by_a_trait_of_an_owner_read_one_is_judged_by_its_own() {
    let view = answered("ana", "Keeper", "KEEP").1.unwrap();
    assert_eq!(payload_in(&view, "SAVED").unwrap()["id"], "desk-bo");
}

#[test]
fn control_a_payload_that_is_no_row_is_delivered_untouched_under_an_owner_rule() {
    let view = answered("ana", "Keeper", "SAY").1.unwrap();
    assert_eq!(payload_in(&view, "SAID"), Some(serde_json::json!({ "text": "hello", "owner": "bo" })));
}

#[test]
fn the_causing_client_is_answered_its_row_less_message_of_a_read_server_emitter() {
    let view = answered("ana", "Teller", "TELL").1.unwrap();
    assert_eq!(payload_in(&view, "TOLD"), Some(serde_json::json!({ "text": "hello" })));
}

#[test]
fn the_causing_clients_dispatch_stream_keeps_its_row_less_message_of_a_read_server_emitter() {
    let kernel = vault_kernel();
    let outcomes = kernel.host_turn(Some("ana")).dispatch("Teller", None, "TELL", Value::Null).unwrap();
    let response = EventResponse::from_process_results(&outcomes, "Teller", "TELL");
    let stream = kernel.request_stream_items(&outcomes, &response, Some("ana"), true);
    let told = |item: &crate::effects::live_push::StreamItem| matches!(&item.payload, crate::effects::live_push::StreamItemPayload::Event(e) if e.event == "TOLD");
    assert!(stream.iter().any(told));
}

fn told_to_a_peer() -> crate::effects::LiveBroadcastItem {
    crate::effects::LiveBroadcastItem {
        event: "TOLD".to_string(),
        payload: Some(Value::object(ValueMap::from_iter([("text".into(), Value::from("hello"))]))),
        source: orbital_core_base::bus_event::BusEventSource { orbital: Some("Main".to_string()), ..orbital_core_base::bus_event::BusEventSource::from_trait("Teller") },
        origin_client_id: Some("ana".to_string()),
        target: crate::effects::LiveTarget::Peers,
        dispatch: None,
        ran_as_ref: None,
        op: None,
    }
}

/// EXEC-FETCH-8.
#[test]
fn a_listening_peer_is_sent_a_row_less_message_of_a_read_server_emitter() {
    let kernel = vault_kernel();
    kernel.mount_client("bo", "Main", ["Hearer"]);
    let sent = kernel.live_item_to(&told_to_a_peer(), "bo").unwrap().expect("bo's page listens to it");
    assert_eq!(sent.payload, Some(Value::object(ValueMap::from_iter([("text".into(), Value::from("hello"))]))));
}

#[test]
fn control_a_peer_with_no_listener_is_not_sent_a_row_less_message() {
    let kernel = vault_kernel();
    assert!(kernel.live_item_to(&told_to_a_peer(), "bo").unwrap().is_none());
}

#[test]
fn an_answer_holding_a_row_that_cannot_be_judged_is_the_error() {
    let view = answered("ana", "Writer", "BREAK").1;
    assert!(view.is_err(), "{view:?}");
}

/// What a stream naming no client, and `ana`'s page mounting `Hearer`, receive of `trait_name`'s `event`, the program
/// session signed in as `bo`.
fn pushed_heard(trait_name: &str, event: &str) -> (String, String) {
    let kernel = vault_kernel();
    kernel.program_turn().bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::from("bo"))])));
    kernel.mount_client("ana", "Main", ["Hearer"]);
    let mut listening = kernel.open_live_stream("ana", None).unwrap();
    let mut stream = kernel.open_anonymous_live_stream();
    let outcomes = kernel.host_turn(Some("bo")).dispatch(trait_name, None, event, Value::Null).unwrap();
    let response = EventResponse::from_process_results(&outcomes, trait_name, event);
    for item in kernel.live_items_of(&response, None) {
        kernel.live_publish(&item);
    }
    let mut anonymous = String::new();
    while let Some(frame) = stream.next(&kernel).unwrap() {
        anonymous.push_str(&serde_json::to_string(&frame).unwrap());
    }
    let mut named = String::new();
    while let Some(frame) = listening.next(&kernel).unwrap() {
        named.push_str(&serde_json::to_string(&kernel.live_stream_value(&frame.item)).unwrap());
    }
    (anonymous, named)
}

#[test]
fn an_anonymous_stream_is_not_sent_a_row_only_the_program_sessions_identity_may_read() {
    let (anonymous, named) = pushed_heard("Writer", "SAVE");
    assert!(!anonymous.contains("s-bo"), "{anonymous}");
    assert!(named.contains("SAVED") && !named.contains("s-bo"), "{named}");
}

#[test]
fn an_anonymous_stream_names_no_route_and_hears_no_push_even_of_a_row_open_to_all() {
    let (anonymous, _) = pushed_heard("Keeper", "KEEP");
    assert!(anonymous.is_empty(), "{anonymous}");
}

#[test]
fn control_a_listening_page_is_sent_a_row_open_to_all() {
    let (_, named) = pushed_heard("Keeper", "KEEP");
    assert!(named.contains("desk-bo"), "{named}");
}

/// `Reader`'s `GO` waits on a service call, then fetches the `Doc` rows its run may read; `Screen`, run by the browser,
/// is bound to them.
fn parking_kernel() -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "Park", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "read_policy": ["=", "@entity.owner", "@user.id"],
                "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
            "traits": [
                { "name": "Reader", "linkedEntity": "Doc",
                  "emits": [{ "event": "LOADED", "scope": "external", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "Doc" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["call-service", "svc", "work", {}], ["fetch", "Doc", { "emit": { "success": "LOADED" } }]] }] } },
                { "name": "Screen", "linkedEntity": "Doc", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PING" }] } }],
            "pages": [] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    for owner in ["ana", "bo"] {
        cache.create("Doc", &Value::object(ValueMap::from_iter([("id".into(), Value::from(format!("doc-{owner}").as_str())), ("owner".into(), Value::from(owner))]))).unwrap();
    }
    let config = KernelConfig {
        service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
        ..crate::support::config()
    };
    let cache = cache as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone(), config);
    kernel.serve_here();
    kernel.answer_calls_by_host();
    kernel.register_schema(schema).unwrap();
    (kernel, cache)
}

fn sign_in(kernel: &RuntimeKernel, session: &str, id: &str) {
    kernel.host_turn(Some(session)).bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::from(id))])));
}

fn sign_out(kernel: &RuntimeKernel, session: &str) {
    let key = super::dispatch_scope::table_key(Some(session)).expect("a plain session id");
    kernel.records.set_identity(&key, super::identity_session::IdentityBinding::Anonymous);
}

/// `ana`'s `GO`, parked on its service call, `meanwhile` run before the host answers it.
fn parked_read(meanwhile: impl FnOnce(&RuntimeKernel)) -> (Arc<RuntimeKernel>, Vec<(String, ProcessEventResult)>, EventResponse) {
    use crate::kernel::scheduler::{drive, Driven, OnAsk};
    use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch};
    use crate::resumable::{IoAnswer, IoReply, IoRequest};
    let (kernel, store) = parking_kernel();
    sign_in(&kernel, "ana", "ana");
    let name = DispatchName::Event { trait_name: "Reader".to_string(), event: "GO".to_string() };
    let start = DispatchStart::new(name, |turn: &crate::kernel::Turn<'_>| turn.start_dispatch("Reader", None, "GO", Value::Null, None, None));
    let token = kernel.host_token().expect("a host-answered kernel has a runner");
    let reply = kernel.host_turn(Some("ana")).post_dispatch(ViewerDispatch::new(None, None, start).asked_by_host(token), PostTo::Viewer);
    let mut meanwhile = Some(meanwhile);
    loop {
        match drive(&kernel, token, &reply, &mut |_| OnAsk::Handed).expect("a host drive outside any turn") {
            Driven::Handed(asked) => {
                if let Some(meanwhile) = meanwhile.take() {
                    meanwhile(&kernel);
                }
                let replies = kernel
                    .posted_requests(asked)
                    .iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match &pending.request {
                            IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                            other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
                        },
                    })
                    .collect();
                assert!(kernel.answer_posted(asked, replies), "the dispatch was parked on the host");
            }
            Driven::Replied => break,
            Driven::Idle => panic!("the posted dispatch neither ended nor asked the host"),
        }
    }
    assert!(meanwhile.is_none(), "GO parked");
    let outcomes = reply.wait().expect("the dispatch ended");
    let mut full = EventResponse::from_process_results(&outcomes, "Reader", "GO");
    kernel.stamp_emitted_sources(&mut full);
    (kernel, outcomes, full)
}

/// The direct answer and the stream `ana`'s connection receives.
fn received(kernel: &RuntimeKernel, outcomes: &[(String, ProcessEventResult)], full: EventResponse) -> [String; 2] {
    let stream = kernel.request_stream_items(outcomes, &full, Some("ana"), true);
    let view = kernel.client_view_for(full, Some("ana")).unwrap();
    [text_of(&view), serde_json::to_string(&stream).unwrap()]
}

// EXEC-FIELD-3: a tab that changed user is sent the whole answer, each row judged for who it is now.
#[test]
fn a_parked_runs_answer_after_its_session_signed_out_holds_its_events_and_no_rows() {
    let (kernel, outcomes, full) = parked_read(|kernel| sign_out(kernel, "ana"));
    for heard in received(&kernel, &outcomes, full) {
        assert!(heard.contains("LOADED"), "{heard}");
        assert!(!heard.contains("doc-ana") && !heard.contains("doc-bo"), "{heard}");
    }
}

#[test]
fn a_parked_runs_answer_after_its_session_switched_user_holds_its_events_and_no_rows_of_the_old_one() {
    let (kernel, outcomes, full) = parked_read(|kernel| sign_in(kernel, "ana", "bo"));
    for heard in received(&kernel, &outcomes, full) {
        assert!(heard.contains("LOADED"), "{heard}");
        assert!(!heard.contains("doc-ana") && !heard.contains("doc-bo"), "{heard}");
    }
}

#[test]
fn control_a_parked_runs_answer_holds_its_rows_when_nobody_signed_out() {
    let (kernel, outcomes, full) = parked_read(|_| {});
    for heard in received(&kernel, &outcomes, full) {
        assert!(heard.contains("doc-ana") && !heard.contains("doc-bo"), "{heard}");
    }
}

#[test]
fn an_answer_naming_no_client_is_judged_as_anonymous_whoever_asked() {
    let (kernel, _, full) = parked_read(|_| {});
    let view = text_of(&kernel.client_view_for(full, None).unwrap());
    assert!(!view.contains("doc-ana"), "{view}");
}

#[test]
fn control_an_answer_read_back_from_json_naming_no_client_is_anonymous() {
    let (kernel, _, full) = parked_read(|_| {});
    let read_back: EventResponse = orbital_core_base::json_value::from_json_str(&text_of(&full)).unwrap();
    let view = text_of(&kernel.client_view_for(read_back, None).unwrap());
    assert!(!view.contains("doc-ana"), "{view}");
}

#[test]
fn control_the_programs_own_answer_naming_no_client_is_anonymous() {
    let kernel = vault_kernel();
    kernel.program_turn().bind_test_identity(Value::object(ValueMap::from_iter([("id".into(), Value::from("bo"))])));
    let outcomes = kernel.program_turn().dispatch("Writer", None, "SAVE", Value::Null).unwrap();
    let mut full = EventResponse::from_process_results(&outcomes, "Writer", "SAVE");
    kernel.stamp_emitted_sources(&mut full);
    let view = text_of(&kernel.client_view_for(full, None).unwrap());
    assert!(!view.contains("s-bo"), "{view}");
}

/// `Painter` and `Gone` run in the browser, `Lister` on the server; `page-1` mounts all but `Gone`.
fn painting_kernel() -> Arc<RuntimeKernel> {
    let paint = serde_json::json!(["render-ui", "main", { "type": "stack", "children": [] }]);
    let idle = serde_json::json!([{ "name": "idle", "isInitial": true }]);
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "Paint", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Tile", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Lister", "linkedEntity": "Tile", "emits": [{ "event": "KEPT", "scope": "external" }, { "event": "UNHEARD" }],
                  "stateMachine": { "states": idle, "transitions": [{ "from": "idle", "to": "idle", "event": "GO",
                      "effects": [paint, ["emit", "UNHEARD", {}], ["emit", "KEPT", {}]] }] } },
                { "name": "Painter", "linkedEntity": "Tile", "dispatch": "client",
                  "stateMachine": { "states": idle, "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [paint] }] } },
                { "name": "Gone", "linkedEntity": "Tile", "dispatch": "client", "emits": [{ "event": "LEFT", "scope": "external" }],
                  "stateMachine": { "states": idle, "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "LEFT", {}]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Lister" }, { "ref": "Painter" }, { "ref": "Gone" }] }] }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel.mount_client("page-1", "Main", ["Lister", "Painter"]);
    kernel
}

type Heard = (Vec<EmittedEvent>, Vec<ClientEffect>);

/// What `client`'s wire answer holds, what its stream holds, and what the step produced.
fn painted(client: &str) -> (Heard, Heard, EventResponse) {
    use crate::effects::live_push::StreamItemPayload;
    let kernel = painting_kernel();
    let mut outcomes = Vec::new();
    for trait_name in ["Lister", "Painter", "Gone"] {
        outcomes.extend(kernel.host_turn(Some(client)).dispatch(trait_name, None, "GO", Value::Null).unwrap());
    }
    let mut full = EventResponse::from_process_results(&outcomes, "Lister", "GO");
    kernel.stamp_emitted_sources(&mut full);
    let view = kernel.client_view_for(full.clone(), Some(client)).unwrap();
    let (mut events, mut effects) = (Vec::new(), Vec::new());
    for item in kernel.request_stream_items(&outcomes, &full, Some(client), true) {
        match item.payload {
            StreamItemPayload::Event(event) => events.push(event),
            StreamItemPayload::Effect(effect) => effects.push(effect),
            other => panic!("an event or effect item: {other:?}"),
        }
    }
    let answered = view.client_effects().into_iter().cloned().collect();
    ((view.emitted_events, answered), (events, effects), full)
}

#[test]
fn a_wire_streams_items_are_what_its_response_holds() {
    let (response, stream, full) = painted("page-1");
    assert_eq!(stream, response);
    assert!(response.0.len() < full.emitted_events.len() && response.1.len() < full.client_effects().len(), "the view dropped something: {response:?}");
}

#[test]
fn control_a_wire_stream_keeps_the_emit_of_a_trait_its_page_mounted() {
    let (_, (events, effects), _) = painted("page-1");
    assert!(events.iter().any(|e| e.event == "KEPT") && !effects.is_empty(), "{events:?} {effects:?}");
}

#[test]
fn a_ticks_emit_a_server_listener_hears_is_not_counted_as_a_discarded_server_effect() {
    let (kernel, _collector) = booted_ticker(false);
    let tick = kernel.program_turn()
        .dispatch_tick("Main", "Ticker", None, "beat", Some("c1"))
        .unwrap();
    assert_eq!(tick.discarded_server_effects, 0);
}

/// `T`'s tick emits BEAT `{ n }`, declared a number; `L` counts each one it hears.
fn counted_beat_schema(n: serde_json::Value) -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [
                { "name": "T", "linkedEntity": "Count", "dispatch": "client",
                  "emits": [{ "event": "BEAT", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                  "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
                  "ticks": [{ "name": "beat", "interval": 1000, "effects": [["emit", "BEAT", { "n": n }]] }] },
                { "name": "L", "linkedEntity": "Count", "dispatch": "client",
                  "listens": [{ "event": "BEAT", "triggers": "HEARD", "source": { "kind": "trait", "trait": "T" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD",
                          "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }] } }
            ]
        }]
    }))
    .unwrap()
}

#[test]
fn a_tick_emit_reaches_its_listener_once() {
    let (kernel, _collector) = client_kernel_with(counted_beat_schema(serde_json::json!(1)));
    kernel.program_turn().dispatch_tick("Main", "T", None, "beat", None).unwrap();
    let row = serde_json::to_value(&kernel.program_turn().snapshot_trait("L", None).entity).unwrap();
    assert_eq!(row["n"].as_f64(), Some(1.0), "{row}");
}

type HopShape = (&'static str, Option<String>, Option<String>, Option<String>, &'static str, Option<&'static str>);

/// The hops one firing of `tick` on a booted `Ticker`'s one instance writes, through the server's start or the browser's.
fn hops_of_start(tick: &str, server_start: bool) -> Vec<HopShape> {
    let (kernel, _collector) = booted_ticker(false);
    let subscription = kernel.hop_feed().subscribe(std::num::NonZeroUsize::new(256).unwrap(), Box::new(|| {}));
    if server_start {
        let turn = kernel.program_turn();
        turn.host_entry()
            .unwrap()
            .tick("Ticker".to_string(), tick.to_string(), |turn, trait_name, tick| {
                turn.start_dispatch_tick(&trait_name, Some(crate::process_result::RUNTIME_SINGLETON), &tick)
            })
            .unwrap();
    } else {
        kernel.program_turn().dispatch_tick("Main", "Ticker", None, tick, None).unwrap();
    }
    // What an emit reaches is its cascade's: the browser drives that itself, after the start has answered.
    let mut hops: Vec<HopShape> = subscription
        .take_all()
        .expect("hops")
        .hops
        .into_iter()
        .filter(|hop| matches!(hop.kind.as_str(), "tick" | "effect"))
        .map(|hop| (hop.kind.as_str(), hop.trait_name, hop.name, hop.event, hop.outcome.as_str(), hop.reason.map(|r| r.as_str())))
        .collect();
    hops.sort();
    hops
}

#[test]
fn the_two_tick_starts_write_the_same_hops() {
    let server = hops_of_start("beat", true);
    assert!(server.iter().any(|hop| hop.2.as_deref() == Some("emit")), "{server:?}");
    assert_eq!(hops_of_start("beat", false), server);
}

#[test]
fn control_the_two_tick_starts_write_the_same_hops_for_a_tick_with_no_emit() {
    let server = hops_of_start("quiet", true);
    assert!(server.iter().any(|hop| hop.0 == "tick"), "{server:?}");
    assert_eq!(hops_of_start("quiet", false), server);
}

/// What one firing of `T.beat` emitting `n` counts as refused, through the server's start or the browser's.
fn refused_by_start(n: serde_json::Value, server_start: bool) -> std::collections::BTreeMap<String, u32> {
    let (kernel, _collector) = client_kernel_with(counted_beat_schema(n));
    let mark = kernel.refusals_mark();
    // Each start's own answer to a refusal is not what is compared here.
    let _ = if server_start {
        kernel.program_turn().dispatch_armed_tick("T", "beat").map(drop)
    } else {
        kernel.program_turn().dispatch_tick("Main", "T", None, "beat", None).map(drop)
    };
    kernel.refused_since(mark)
}

#[test]
fn the_two_tick_starts_count_the_same_refusals() {
    let server = refused_by_start(serde_json::json!("x"), true);
    assert!(!server.is_empty(), "control: the server's start refuses the payload");
    assert_eq!(refused_by_start(serde_json::json!("x"), false), server);
}

#[test]
fn control_the_two_tick_starts_refuse_nothing_of_a_good_payload() {
    assert!(refused_by_start(serde_json::json!(1), true).is_empty());
    assert!(refused_by_start(serde_json::json!(1), false).is_empty());
}

/// The program's `Poller` fetches a `Quick`-stored row in its tick, so the firing waits on the store's process.
fn parking_tick_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "Notes",
              "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "store": "Quick",
                  "fields": [{ "name": "id", "type": "string" }] },
              "traits": [], "pages": [] },
            { "name": "Work",
              "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Poller", "linkedEntity": "Job",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "POLLED" }] },
                  "ticks": [
                      { "name": "poll", "interval": 1000, "effects": [["fetch", "Note", { "id": "q1", "emit": { "success": "POLLED", "failure": "POLLED" } }]] },
                      { "name": "beat", "interval": 1000, "effects": [["log", "tick"]] }] }],
              "pages": [] },
            { "name": "Quick",
              "entity": { "name": "QuickMirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "QuickDriver", "linkedEntity": "QuickMirror",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                      "transitions": [{ "from": "ready", "to": "ready", "event": "ROW_READ",
                          "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "q1" } }]] }] } }],
              "pages": [{ "name": "Quick", "path": "", "protocol": "boot", "traits": [{ "ref": "QuickDriver" }] }] }
        ]
    }))
    .unwrap()
}

#[test]
fn a_tick_that_must_park_runs_through_the_browsers_start() {
    let kernel = server_kernel_with(parking_tick_schema());
    let ran = kernel.program_turn().dispatch_tick("Work", "Poller", None, "poll", None);
    assert!(ran.as_ref().is_ok_and(|tick| tick.outcome.executed), "{:?}", ran.err());
}

#[test]
fn control_a_tick_that_must_park_runs_through_the_servers_start() {
    let kernel = server_kernel_with(parking_tick_schema());
    let ran = kernel.program_turn().dispatch_armed_tick("Poller", "poll").unwrap();
    assert!(ran.iter().any(|(name, outcome)| name == "Poller" && outcome.executed), "the tick ran");
}

#[test]
fn control_a_tick_that_waits_on_nothing_runs_through_the_browsers_start() {
    let kernel = server_kernel_with(parking_tick_schema());
    let ran = kernel.program_turn().dispatch_tick("Work", "Poller", None, "beat", None).unwrap();
    assert!(ran.outcome.executed);
}
