// EXEC-DIST-6 with EXEC-DIST-17: a leg posted only because the host owns the state it reaches carries no data effect,
// and it runs where that state's owner is: `residence: server`. A host routes by residence alone (`residence-transport.ts`
// `route`: `browser` runs in-process against the browser store, `server` and none go to the server), so a leg marked
// `browser` would never reach the host that decides it.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, LegResidence};
use orbital_core_runtime::config::ProgramHalves;
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use serde_json::json;

/// `setup-browser-run-button` of `client_legs/cases.json`: a `[client]` button's emit reaches a server-run trait.
fn program() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "orb", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Setup",
            "entity": { "name": "Probe", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Page", "dispatch": "client", "emits": [{ "event": "MODEL_FIT", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "resting", "isInitial": true }],
                    "transitions": [{ "from": "resting", "to": "resting", "event": "CHECK", "effects": [["emit", "MODEL_FIT", {}]] }] } },
                { "name": "Fit", "listens": [{ "event": "MODEL_FIT", "triggers": "MEASURE", "source": { "kind": "trait", "trait": "Page" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "measuring" }],
                    "transitions": [{ "from": "idle", "to": "measuring", "event": "MEASURE", "effects": [] }] } }
            ]
        }]
    }))
    .unwrap()
}

/// The browser kernel of a page that has a server.
fn with_server(schema: OrbitalSchema) -> EmbeddedKernel {
    EmbeddedKernel::with_halves(schema, "tab", None, ProgramHalves::Split, crate::support::SCHEDULER).unwrap()
}

/// Where a host that routes by residence sends a leg (`residence-transport.ts` `route`).
fn reaches_the_server(leg: &EventRequest) -> bool {
    leg.residence != Some(LegResidence::Browser)
}

fn owner_decided_leg() -> EventRequest {
    let browser = with_server(program());
    let wire = browser.dispatch("Page", None, "CHECK", Value::Null).unwrap();
    assert_eq!(wire.server_legs.len(), 1, "the browser stepped Fit, which only the host decides, so it posts Fit's step");
    wire.server_legs[0].leg.clone()
}

#[test]
fn an_owner_decided_leg_with_no_data_effect_runs_on_the_server() {
    let leg = owner_decided_leg();
    assert_eq!(leg.target_trait.as_deref(), Some("Fit"));
    assert_eq!(leg.residence, Some(LegResidence::Server), "the host owns Fit's state, so the leg runs there: {leg:?}");
}

#[test]
fn a_host_that_routes_by_residence_delivers_the_owner_decided_leg_to_the_server_kernel() {
    let leg = owner_decided_leg();
    assert!(reaches_the_server(&leg), "a residence router runs a browser leg in-process: {leg:?}");
    let host = EmbeddedServer::new(program(), crate::support::SCHEDULER).unwrap();
    host.set_stateful(false);
    crate::support::mount_session(&host, "Setup", "tab");
    let ServerProgress::Done(answer) = host.start("Setup", leg).unwrap() else {
        panic!("the leg needs no host I/O");
    };
    assert_eq!(answer.states.get("Fit").map(String::as_str), Some("measuring"), "the server decided Fit's step: {answer:?}");
}

/// `setup-browser-run-button` whose `[client]` button also saves a draft to the browser store.
fn drafting_program() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "orb", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Setup",
            "entity": { "name": "Probe", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Draft", "persistence": "persistent", "collection": "drafts", "browser": true,
                                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] }],
            "traits": [
                { "name": "Page", "dispatch": "client", "emits": [{ "event": "MODEL_FIT", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "resting", "isInitial": true }],
                    "transitions": [{ "from": "resting", "to": "resting", "event": "CHECK",
                                      "effects": [["persist", "create", "Draft", { "title": "x" }], ["emit", "MODEL_FIT", {}]] }] } },
                { "name": "Fit", "listens": [{ "event": "MODEL_FIT", "triggers": "MEASURE", "source": { "kind": "trait", "trait": "Page" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "measuring" }],
                    "transitions": [{ "from": "idle", "to": "measuring", "event": "MEASURE", "effects": [] }] } }
            ]
        }]
    }))
    .unwrap()
}

#[test]
fn a_dispatch_that_saves_browser_rows_and_reaches_a_host_owned_trait_posts_a_leg_to_each_place() {
    let browser = with_server(drafting_program());
    let wire = browser.dispatch("Page", None, "CHECK", Value::Null).unwrap();
    assert!(wire.response.error.is_none(), "one dispatch producing both kinds of leg is no mix: {:?}", wire.response.error);
    let placed: Vec<(Option<&str>, Option<LegResidence>)> =
        wire.server_legs.iter().map(|posted| (posted.leg.target_trait.as_deref(), posted.leg.residence)).collect();
    assert_eq!(
        placed,
        [(Some("Page"), Some(LegResidence::Browser)), (Some("Fit"), Some(LegResidence::Server))],
        "the draft runs against the browser store, Fit's step where its state's owner is"
    );
    let host = EmbeddedServer::new(drafting_program(), crate::support::SCHEDULER).unwrap();
    host.set_stateful(false);
    crate::support::mount_session(&host, "Setup", "tab");
    let to_server: Vec<EventRequest> = wire.server_legs.iter().map(|posted| posted.leg.clone()).filter(reaches_the_server).collect();
    assert_eq!(to_server.len(), 1, "a residence router sends only Fit's leg to the server");
    let ServerProgress::Done(answer) = host.start("Setup", to_server[0].clone()).unwrap() else {
        panic!("the leg needs no host I/O");
    };
    assert_eq!(answer.states.get("Fit").map(String::as_str), Some("measuring"), "the server decided Fit's step: {answer:?}");
}

#[test]
fn control_a_leg_whose_own_effects_mix_browser_rows_and_server_work_is_still_refused() {
    let program: OrbitalSchema = from_json_value(&json!({
        "name": "notes", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Notes",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes", "browser": true,
                        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Item", "persistence": "persistent", "collection": "items",
                                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] }],
            "traits": [{ "name": "Editor", "linkedEntity": "Note", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE",
                                    "effects": [["persist", "create", "Note", { "title": "x" }], ["persist", "create", "Item", { "title": "x" }]] }] } }]
        }]
    }))
    .unwrap();
    let wire = EmbeddedKernel::new(program, "tab", crate::support::SCHEDULER).unwrap().dispatch("Editor", None, "SAVE", Value::Null).unwrap();
    assert!(wire.server_legs.is_empty(), "one leg cannot run in both places: {:?}", wire.server_legs);
    assert!(wire.response.error.as_deref().is_some_and(|e| e.starts_with("residence: one dispatch of Editor on SAVE")), "{:?}", wire.response.error);
}

#[test]
fn control_a_leg_whose_effects_touch_only_browser_rows_stays_in_the_browser() {
    let program: OrbitalSchema = from_json_value(&json!({
        "name": "notes", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Notes",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes", "browser": true,
                        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{ "name": "Editor", "linkedEntity": "Note", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Note", { "title": "x" }]] }] } }]
        }]
    }))
    .unwrap();
    let browser = EmbeddedKernel::new(program, "tab", crate::support::SCHEDULER).unwrap();
    let wire = browser.dispatch("Editor", None, "SAVE", Value::Null).unwrap();
    assert_eq!(wire.server_legs.len(), 1, "the persist leaves as a leg");
    assert_eq!(wire.server_legs[0].leg.residence, Some(LegResidence::Browser), "browser-stored rows run against the browser store");
}

#[test]
fn every_leg_a_client_kernel_posts_names_its_residence() {
    for schema in [program(), drafting_program()] {
        let browser = with_server(schema);
        let wire = browser.dispatch("Page", None, "CHECK", Value::Null).unwrap();
        assert!(!wire.server_legs.is_empty());
        for posted in &wire.server_legs {
            assert!(posted.leg.residence.is_some(), "a residence-routed host cannot place a leg with none: {:?}", posted.leg);
        }
    }
}

/// A static page: no server runs a half, and its rows may be the browser's.
#[test]
fn with_no_server_an_owner_decided_leg_names_no_place_so_the_page_runs_it() {
    let page = EmbeddedKernel::new(drafting_program(), "tab", crate::support::SCHEDULER).unwrap();
    let wire = page.dispatch("Page", None, "CHECK", Value::Null).unwrap();
    let placed: Vec<(Option<&str>, Option<LegResidence>)> =
        wire.server_legs.iter().map(|posted| (posted.leg.target_trait.as_deref(), posted.leg.residence)).collect();
    assert_eq!(placed, [(Some("Page"), Some(LegResidence::Browser)), (Some("Fit"), None)]);
}

#[test]
fn control_with_no_server_a_leg_that_needs_server_rows_still_names_the_server() {
    let program: OrbitalSchema = from_json_value(&json!({
        "name": "items", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Items",
            "entity": { "name": "Item", "persistence": "persistent", "collection": "items",
                        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{ "name": "Editor", "linkedEntity": "Item", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Item", { "title": "x" }]] }] } }]
        }]
    }))
    .unwrap();
    let wire = EmbeddedKernel::new(program, "tab", crate::support::SCHEDULER).unwrap().dispatch("Editor", None, "SAVE", Value::Null).unwrap();
    assert_eq!(wire.server_legs[0].leg.residence, Some(LegResidence::Server), "a page with no server must hear that it cannot save");
}

/// A server-run trait's own start, on a page with no server: `effects` are its `INIT`.
fn started_with(effects: serde_json::Value) -> Option<LegResidence> {
    let program: OrbitalSchema = from_json_value(&json!({
        "name": "docs", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Docs",
            "entity": { "name": "Item", "persistence": "persistent", "collection": "items",
                        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{ "name": "Machine", "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }] } }]
        }]
    }))
    .unwrap();
    let wire = EmbeddedKernel::new(program, "tab", crate::support::SCHEDULER).unwrap().dispatch("Machine", None, "INIT", Value::Null).unwrap();
    assert_eq!(wire.server_legs.len(), 1);
    wire.server_legs[0].leg.residence
}

#[test]
fn with_no_server_a_server_traits_start_that_needs_nothing_names_no_place() {
    assert_eq!(started_with(json!([["set", "@entity.title", "x"]])), None);
}

#[test]
fn control_with_no_server_a_server_traits_start_that_reads_server_rows_names_the_server() {
    assert_eq!(started_with(json!([["fetch", "Item", {}]])), Some(LegResidence::Server));
}

/// EXEC-DIST-6: the place is the whole cascade's. `Fit` needs nothing, the `Saver` its emit reaches writes server rows.
#[test]
fn with_no_server_a_step_whose_emit_reaches_server_rows_names_the_server() {
    let with_saver = |hears: &str| -> Option<LegResidence> {
        let program: OrbitalSchema = from_json_value(&json!({
            "name": "docs", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Docs",
                "entity": { "name": "Item", "persistence": "persistent", "collection": "items",
                            "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [
                    { "name": "Fit", "linkedEntity": "Item", "emits": [{ "event": "FITTED", "scope": "external" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "FITTED", {}]] }] } },
                    { "name": "Saver", "linkedEntity": "Item",
                      "listens": [{ "event": hears, "triggers": "SAVE", "source": { "kind": "trait", "trait": "Fit" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Item", { "title": "x" }]] }] } }
                ]
            }]
        }))
        .unwrap();
        let wire = EmbeddedKernel::new(program, "tab", crate::support::SCHEDULER).unwrap().dispatch("Fit", None, "INIT", Value::Null).unwrap();
        wire.server_legs[0].leg.residence
    };
    assert_eq!(with_saver("FITTED"), Some(LegResidence::Server));
    assert_eq!(with_saver("OTHER"), None, "control: a listener the step does not reach changes nothing");
}

/// The listener sits on a page not loaded yet: the kernel holds only its record, so what it would run is unknown.
#[test]
fn with_no_server_a_step_heard_by_a_server_trait_of_a_page_not_loaded_yet_names_the_server() {
    let heard_as = |event: &str, mode: &str| -> Option<LegResidence> {
        let program: OrbitalSchema = from_json_value(&json!({
            "name": "docs", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Docs",
                "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Fit", "linkedEntity": "Item", "emits": [{ "event": "FITTED", "scope": "external" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "FITTED", {}]] }] } }]
            }],
            "lazyPages": [{ "path": "/late", "name": "Late", "access": "public", "orbital": "Late", "orbRef": "lazy/Late.orb", "places": ["Saver"],
                "traits": [{ "name": "Saver", "dispatchMode": mode, "embeds": [],
                    "listens": [{ "event": event, "triggers": "SAVE", "source": { "kind": "trait", "trait": "Fit" } }] }] }]
        }))
        .unwrap();
        let wire = EmbeddedKernel::new(program, "tab", crate::support::SCHEDULER).unwrap().dispatch("Fit", None, "INIT", Value::Null).unwrap();
        wire.server_legs[0].leg.residence
    };
    assert_eq!(heard_as("FITTED", "persistedAwaited"), Some(LegResidence::Server));
    assert_eq!(heard_as("OTHER", "persistedAwaited"), None, "control: it hears something else");
    assert_eq!(heard_as("FITTED", "hybridClientOnly"), None, "control: the page runs a browser trait itself");
}
