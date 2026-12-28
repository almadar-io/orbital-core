// A client-only trait whose data effects all live in the browser store still owes the host its leg: the host runs it against the store (twin of `seedBrowserLeg`, `almadar-runtime/src/evaluation/client-role.ts`; ui `OrbPreview.browser-stored-entity`).
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_runtime::effects::response::LegResidence;
use orbital_core_runtime::ServerLegCollector;
use serde_json::json;
use std::sync::Arc;
use {
    orbital_core_base::effect_types::RuntimeEnvironment,
    orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value,
    orbital_core_runtime::effects::executor::EffectDelegate,
};
use {
    orbital_core_runtime::config::KernelConfig,
    orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache},
    orbital_core_runtime::kernel::RuntimeKernel,
};

fn kernel(effects: serde_json::Value, local: bool) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "books",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices", "browser": local,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice", "dispatch": if local { json!("client") } else { json!(null) },
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }] } }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::client().register(schema)
}

fn init(k: &RuntimeKernel) -> orbital_core_runtime::kernel::ClientDispatch {
    k.program_turn().dispatch_with_server_leg(
        "Books",
        "InvoiceList",
        None,
        "INIT",
        Value::Null,
        Some("c1"),
    )
    .unwrap()
}

#[test]
fn a_client_only_fetch_of_a_browser_stored_entity_owes_the_host_its_leg() {
    let d = init(&kernel(json!([["fetch", "Invoice", {}]]), true));
    assert_eq!(d.mode, DispatchMode::HybridClientOnly);
    assert_eq!(d.server_legs.len(), 1);
    assert_eq!(d.server_legs[0].event, "INIT");
    assert_eq!(
        d.server_legs[0].target_trait.as_deref(),
        Some("InvoiceList")
    );
}

#[test]
fn control_a_client_only_trait_with_no_data_effect_posts_nothing() {
    let d = init(&kernel(
        json!([["render-ui", "main", { "type": "typography", "content": "x" }]]),
        true,
    ));
    assert_eq!(d.mode, DispatchMode::HybridClientOnly);
    assert!(d.server_legs.is_empty());
}

#[test]
fn control_a_server_entity_fetch_still_posts_its_leg() {
    let d = init(&kernel(json!([["fetch", "Invoice", {}]]), false));
    assert_eq!(d.mode, DispatchMode::PersistedAwaited);
    assert_eq!(d.server_legs.len(), 1);
}

// The host ran the browser leg's cascade on a client-only trait (`LOADED` after `INIT`): its reported state continues from
// the state the leg carried, so the client adopts it. A host that reports a client-only trait it never ran keeps no say.
fn cascade_kernel() -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "books",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices", "browser": true,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "browsing" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [["fetch", "Invoice", { "emit": { "success": "LOADED" } }]] },
                        { "from": "loading", "to": "browsing", "event": "LOADED", "effects": [] }
                    ] } }]
        }]
    }))
    .unwrap();
    let k = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig {
            environment: RuntimeEnvironment::Client,
            delegate: Some(Arc::new(ServerLegCollector::new()) as Arc<dyn EffectDelegate>),
            ..KernelConfig::new(crate::support::SCHEDULER)
        },
    );
    k.register_schema(schema).unwrap();
    k.program_turn().dispatch_with_server_leg(
        "Books",
        "InvoiceList",
        None,
        "INIT",
        Value::Null,
        Some("c1"),
    )
    .unwrap();
    k
}

fn host_answer(
    transitions: serde_json::Value,
) -> orbital_core_runtime::effects::response::EventResponse {
    from_json_value(&json!({
        "success": true, "transitioned": true,
        "states": { "InvoiceList": "browsing" },
        "emittedEvents": [{ "event": "LOADED", "payload": { "data": [] },
            "source": { "orbital": "Books", "trait": "InvoiceList", "dispatched": true } }],
        "transitions": transitions
    }))
    .unwrap()
}

fn state_of(k: &RuntimeKernel) -> Option<String> {
    k.program_turn().get_state("InvoiceList", None).map(|s| s.current_state)
}

#[test]
fn a_client_only_trait_adopts_the_state_the_host_ran_it_to() {
    let k = cascade_kernel();
    assert_eq!(state_of(&k).as_deref(), Some("loading"));
    k.program_turn().apply_server_response(
        &host_answer(json!([
            { "trait": "InvoiceList", "from": "loading", "to": "loading", "event": "INIT", "owner": "session", "crossing": false, "effects": [] },
            { "trait": "InvoiceList", "from": "loading", "to": "browsing", "event": "LOADED", "owner": "session", "crossing": false, "effects": [] }
        ])),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(state_of(&k).as_deref(), Some("browsing"));
}

#[test]
fn control_a_client_only_trait_the_host_did_not_run_keeps_its_own_state() {
    let k = cascade_kernel();
    k.program_turn().apply_server_response(&host_answer(json!([])), &Default::default())
        .unwrap();
    assert_eq!(state_of(&k).as_deref(), Some("loading"));
}

fn batch(entity: &str) -> serde_json::Value {
    json!([["persist", "batch", [["create", entity, { "id": "a" }]]]])
}

#[test]
fn a_persist_batch_on_a_browser_stored_entity_owes_the_host_a_browser_leg() {
    let d = init(&kernel(batch("Invoice"), true));
    assert_eq!(d.server_legs.len(), 1);
    assert_eq!(d.server_legs[0].residence, Some(LegResidence::Browser));
    assert_eq!(d.response.error, None);
}

#[test]
fn control_a_persist_batch_on_a_server_entity_posts_a_server_leg() {
    let d = init(&kernel(batch("Invoice"), false));
    assert_eq!(d.server_legs.len(), 1);
    assert_eq!(d.server_legs[0].residence, Some(LegResidence::Server));
}

fn two_entity_kernel(effects: serde_json::Value) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "books",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices", "browser": true,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }] } }]
        }, {
            "name": "Notes",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": []
        }]
    }))
    .unwrap();
    crate::support::TestKernel::client().register(schema)
}

#[test]
fn a_batch_naming_a_browser_and_a_server_entity_is_refused_as_mixed() {
    let ops = json!([["persist", "batch", [["create", "Invoice", { "id": "a" }], ["create", "Note", { "id": "b" }]]]]);
    let d = init(&two_entity_kernel(ops));
    assert!(d.server_legs.is_empty());
    assert!(d.response.error.as_deref().is_some_and(|e| e.starts_with("residence: one dispatch of InvoiceList on INIT")));
}

#[test]
fn a_browser_batch_beside_a_server_write_is_refused_as_mixed() {
    let effects = json!([
        ["persist", "batch", [["create", "Invoice", { "id": "a" }]]],
        ["persist", "create", "Note", { "id": "b" }]
    ]);
    let d = init(&two_entity_kernel(effects));
    assert!(d.server_legs.is_empty());
    assert!(d.response.error.as_deref().is_some_and(|e| e.starts_with("residence:")));
}

fn mock_guest_program() -> serde_json::Value {
    json!({
        "name": "Diary", "typeContractVersion": 1,
        "orbitals": [{ "name": "Diary",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "NoteView", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "hi" }]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "NoteView" }] }] }]
    })
}

fn open_result(d: &orbital_core_runtime::kernel::ClientDispatch) -> String {
    format!("{:?}", d.outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find(|r| matches!(&r.effect, orbital_core_base::effect_types::Effect::Custom { name, .. } if name == "program/open")).map(|r| (&r.outcome, &r.return_value, &r.error)))
}

#[test]
fn a_browser_opens_a_local_mock_guest_itself_and_posts_no_leg() {
    let d = init(&kernel(json!([["program/open", ["quote", mock_guest_program().to_string()], { "local": true }]]), true));
    let opened = open_result(&d);
    assert!(!opened.contains("Delegated") && opened.contains("guest-"), "the guest opened in the browser kernel: {opened}");
    assert!(d.server_legs.is_empty());
}

#[test]
fn control_a_browser_leaves_a_guest_without_local_to_the_host() {
    let d = init(&kernel(json!([["program/open", ["quote", mock_guest_program().to_string()], { "integrations": "live" }]]), true));
    let opened = open_result(&d);
    assert!(opened.contains("Delegated(Server)"), "a server-site open is the host's: {opened}");
}

// A `[client]` list reloads when a `[client]` form saves (the Orb docs notes example, G-CROSS-789): the list's fetch of
// browser-stored rows is its own server work, posted as its own leg wherever its emitter ran (EXEC-DIST-2, EXEC-DIST-10),
// whether the form's own step delegates (a persist) or only emits. Twin: `OrbPreview.browser-store-sibling-reload`.
fn sibling_reload_kernel(form_persists: bool, list_fetches: bool) -> std::sync::Arc<RuntimeKernel> {
    let save = if form_persists {
        json!([["persist", "create", "Note", {}], ["emit", "NOTE_SAVED", {}]])
    } else {
        json!([["emit", "NOTE_SAVED", {}]])
    };
    let reload = if list_fetches { json!([["fetch", "Note", {}]]) } else { json!([]) };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "notes",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Notes",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes", "browser": true,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "NoteList", "linkedEntity": "Note", "dispatch": "client",
                  "listens": [{ "event": "NOTE_SAVED", "triggers": "RELOAD", "source": { "kind": "trait", "trait": "NoteForm" } }],
                  "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }, { "name": "loading" }],
                    "transitions": [{ "from": "ready", "to": "loading", "event": "RELOAD", "effects": reload }] } },
                { "name": "NoteForm", "linkedEntity": "Note", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "editing", "isInitial": true }],
                    "transitions": [{ "from": "editing", "to": "editing", "event": "SAVE", "effects": save }] } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::client().register(schema)
}

fn save(k: &RuntimeKernel) -> Vec<(String, Option<String>, Option<String>)> {
    k.program_turn().mount_traits(["NoteList", "NoteForm"]);
    k.program_turn().dispatch_with_server_leg("Notes", "NoteForm", None, "SAVE", Value::Null, Some("c1"))
        .unwrap()
        .server_legs
        .iter()
        .map(|l| (l.event.clone(), l.target_trait.clone(), l.source_trait.clone()))
        .collect()
}

fn leg(event: &str, target: &str, source: &str) -> (String, Option<String>, Option<String>) {
    (event.to_string(), Some(target.to_string()), Some(source.to_string()))
}

#[test]
fn a_client_list_reached_by_a_saving_client_form_posts_its_reload_after_the_save() {
    assert_eq!(
        save(&sibling_reload_kernel(true, true)),
        vec![leg("SAVE", "NoteForm", "NoteForm"), leg("RELOAD", "NoteList", "NoteForm")]
    );
}

#[test]
fn control_a_client_list_whose_reload_owes_nothing_rides_no_leg_of_its_own() {
    assert_eq!(save(&sibling_reload_kernel(true, false)), vec![leg("SAVE", "NoteForm", "NoteForm")]);
}

#[test]
fn a_client_list_reached_by_a_client_form_that_only_emits_posts_its_reload() {
    assert_eq!(save(&sibling_reload_kernel(false, true)), vec![leg("RELOAD", "NoteList", "NoteForm")]);
}

#[test]
fn control_a_client_chain_with_no_data_effect_posts_nothing() {
    assert!(save(&sibling_reload_kernel(false, false)).is_empty());
}

#[test]
fn a_folded_server_emit_opens_a_local_mock_guest_in_the_browser() {
    let open = json!([["program/open", ["quote", mock_guest_program().to_string()], { "local": true }]]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "books", "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": open }] } }]
        }]
    }))
    .unwrap();
    let k = crate::support::TestKernel::client().register(schema);
    let answer = from_json_value(&json!({ "success": true,
        "emittedEvents": [{ "event": "OPEN", "source": { "orbital": "Books", "trait": "InvoiceList" } }] }))
    .unwrap();
    let folded = k.program_turn().apply_server_response(&answer, &Default::default()).unwrap();
    let opened = format!("{folded:?}");
    assert!(opened.contains("guest-") && !opened.contains("answers later"), "{opened}");
}

/// std-guest-session's shape: a server trait asks, the `[client]` trait opens with routed outcomes.
#[test]
fn a_local_open_asked_by_a_server_emit_answers_its_success_route_in_the_browser() {
    let open = json!([["program/open", ["quote", mock_guest_program().to_string()], { "local": true },
        { "emit": { "success": "GUEST_OPENED", "failure": "GUEST_FAILED" } }]]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "books", "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Session", "linkedEntity": "Invoice",
                  "emits": [{ "event": "LOCAL_OP", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "LOCAL_OP", {}]] }] } },
                { "name": "Front", "linkedEntity": "Invoice", "dispatch": "client",
                  "listens": [{ "event": "LOCAL_OP", "triggers": "LOCAL_OP", "source": { "kind": "trait", "trait": "Session" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "opening" }, { "name": "opened" }, { "name": "failed" }],
                      "transitions": [
                          { "from": "idle", "to": "opening", "event": "LOCAL_OP", "effects": open },
                          { "from": "opening", "to": "opened", "event": "GUEST_OPENED" },
                          { "from": "opening", "to": "failed", "event": "GUEST_FAILED" }
                      ] } }
            ]
        }]
    }))
    .unwrap();
    let k = crate::support::TestKernel::client().register(schema);
    let answer = from_json_value(&json!({ "success": true,
        "emittedEvents": [{ "event": "LOCAL_OP", "source": { "orbital": "Books", "trait": "Session", "dispatched": true } }] }))
    .unwrap();
    let folded = k.program_turn().apply_server_response(&answer, &Default::default()).unwrap();
    assert_eq!(k.program_turn().get_state("Front", None).map(|s| s.current_state).as_deref(), Some("opened"), "{folded:?}");
}
