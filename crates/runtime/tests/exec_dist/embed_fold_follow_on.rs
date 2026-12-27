// A fold can run an arm that owes the host a leg (a browser-stored refetch after a persist's success): the fold hands that leg back instead of losing it (twin of `applyOrbitalEventResponse`'s own continuations, `almadar-runtime/src/evaluation/client-role.ts`; ui `OrbPreview.browser-stored-entity`).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::EmbeddedKernel;
use {orbital_core_base::bus_event::{BusEventSource, EmittedEvent}, orbital_core_runtime::effects::response::EventResponse, orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::json;
use std::collections::HashSet;

fn kernel(local: bool) -> EmbeddedKernel {
    kernel_counting(local, json!([["fetch", "Invoice", {}]]))
}

fn kernel_counting(local: bool, count: serde_json::Value) -> EmbeddedKernel {
    let dispatch = if local { json!("client") } else { json!(null) };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "books",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices", "browser": local,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "InvoiceList", "linkedEntity": "Invoice", "dispatch": dispatch,
                  "emits": [{ "event": "ADDED", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "browsing", "isInitial": true }, { "name": "loading" }],
                    "transitions": [
                        { "from": "browsing", "to": "browsing", "event": "ADD", "effects": [["persist", "create", "Invoice", {}, { "emit": { "success": "ADDED" } }]] },
                        { "from": "browsing", "to": "loading", "event": "ADDED", "effects": [["fetch", "Invoice", {}]] },
                        { "from": "loading", "to": "loading", "event": "NOTE", "effects": [] }] } },
                { "name": "Tally", "linkedEntity": "Invoice", "dispatch": dispatch,
                  "listens": [{ "event": "ADDED", "source": { "kind": "trait", "trait": "InvoiceList" }, "triggers": "COUNT" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "counting" }],
                    "transitions": [{ "from": "idle", "to": "counting", "event": "COUNT", "effects": count }] } }
            ]
        }, {
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Badge", "linkedEntity": "Note", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                    "transitions": [{ "from": "off", "to": "on", "event": "FLIP", "effects": [] }] } }]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap()
}

fn added() -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "ADDED".to_string(),
            payload: None,
            source: Some(BusEventSource {
                r#trait: Some("InvoiceList".to_string()),
                ..Default::default()
            }),
        }],
        ..Default::default()
    }
}

fn fold(k: &EmbeddedKernel) -> orbital_core_runtime::embed::wire::AppliedWire {
    k.apply_server_response(&added(), &HashSet::new()).unwrap()
}

// The kernel names the fold's rejections its caller hears: a failed effect surfaces, an event that moved nothing does not.
#[test]
fn a_fold_whose_listener_effect_fails_surfaces_that_failure_to_its_caller() {
    let applied = fold(&kernel_counting(true, json!([["set", "@entity.app", ["behavior/ref", "Indigo Pioneer"]]])));
    let codes: Vec<_> = applied.surfaced.iter().map(|r| (r.code, r.trait_name.as_deref())).collect();
    assert_eq!(codes, vec![(orbital_core_runtime::effects::response::TransitionRejectionCode::EffectFailed, Some("Tally"))]);
    assert!(
        applied.response.rejections.iter().flatten().all(|r| !r.code.is_failure() || applied.surfaced.contains(r)),
        "every failure in the fold is surfaced"
    );
}

#[test]
fn control_a_clean_fold_surfaces_nothing() {
    assert!(fold(&kernel(true)).surfaced.is_empty());
}

#[test]
fn a_trait_continuing_its_own_emit_with_browser_data_gets_its_leg_back() {
    let applied = fold(&kernel(true));
    assert_eq!(
        applied.server_legs.len(),
        2,
        "the own continuation and the browser-data listener"
    );
    let own = applied
        .server_legs
        .iter()
        .find(|r| r.leg.target_trait.as_deref() == Some("InvoiceList"))
        .expect("the trait's own leg");
    assert_eq!(own.orbital, "Books");
    assert_eq!(own.leg.event, "ADDED");
    assert_eq!(own.leg.client_id.as_deref(), Some("c1"));
}

#[test]
fn a_trait_continuing_its_own_emit_with_server_data_also_gets_its_leg_back() {
    let applied = fold(&kernel(false));
    let own: Vec<_> = applied
        .server_legs
        .iter()
        .filter(|r| r.leg.target_trait.as_deref() == Some("InvoiceList"))
        .collect();
    assert_eq!(own.len(), 1);
}

// G-ORBITAL-CORE-269: a residence-routed host sends a leg by `residence` alone, so every leg a fold hands back names where it runs.
#[test]
fn every_leg_a_fold_hands_back_names_its_residence() {
    use orbital_core_runtime::effects::response::LegResidence;
    let browser = fold(&kernel(true));
    assert!(!browser.server_legs.is_empty());
    assert!(
        browser.server_legs.iter().all(|r| r.leg.residence == Some(LegResidence::Browser)),
        "browser-stored rows run against the browser store: {:?}",
        browser.server_legs.iter().map(|r| (&r.leg.target_trait, r.leg.residence)).collect::<Vec<_>>()
    );
    let server = fold(&kernel(false));
    assert!(!server.server_legs.is_empty());
    assert!(
        server.server_legs.iter().all(|r| r.leg.residence == Some(LegResidence::Server)),
        "control: server data runs on the host: {:?}",
        server.server_legs.iter().map(|r| (&r.leg.target_trait, r.leg.residence)).collect::<Vec<_>>()
    );
}

#[test]
fn control_a_listener_whose_data_lives_on_the_server_is_not_posted_from_a_fold() {
    let applied = fold(&kernel(false));
    assert!(applied
        .server_legs
        .iter()
        .all(|r| r.leg.target_trait.as_deref() != Some("Tally")));
}

#[test]
fn control_a_fold_that_delegates_nothing_has_no_legs() {
    let k = kernel(true);
    let applied = k
        .apply_server_response(
            &EventResponse {
                success: true,
                ..Default::default()
            },
            &HashSet::new(),
        )
        .unwrap();
    assert!(applied.server_legs.is_empty());
}

#[test]
fn the_delegated_effects_of_a_fold_do_not_ride_the_next_dispatch() {
    let k = kernel(true);
    fold(&k);
    let next = k
        .dispatch("InvoiceList", None, "NOTE", Value::Null)
        .unwrap();
    assert!(
        next.server_legs.is_empty(),
        "a state-only arm owes the host no delegated work"
    );
}

#[test]
fn control_a_server_traits_dispatch_posts_only_its_own_leg_after_a_fold() {
    let k = kernel(false);
    fold(&k);
    let next = k
        .dispatch("InvoiceList", None, "NOTE", Value::Null)
        .unwrap();
    let posted: Vec<_> = next.server_legs.iter().map(|r| (r.leg.event.as_str(), r.leg.target_trait.as_deref())).collect();
    assert_eq!(posted, vec![("NOTE", Some("InvoiceList"))], "the fold's own effects do not ride along");
}

/// A client-run `Pager` hears the host's `ANSWERED` and asks again; `Fetcher` (server data) hears the ask in the fold.
fn pager() -> EmbeddedKernel {
    EmbeddedKernel::new(pager_schema(), "c1", crate::support::SCHEDULER).unwrap()
}

fn pager_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "paging",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Board",
            "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Pager", "linkedEntity": "Invoice", "dispatch": "client",
                  "emits": [{ "event": "ASK", "scope": "external" }],
                  "listens": [{ "event": "ANSWERED", "source": { "kind": "trait", "trait": "Fetcher" }, "triggers": "NEXT" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "NEXT", "effects": [["emit", "ASK", { "page": 2 }]] }] } },
                { "name": "Fetcher", "linkedEntity": "Invoice",
                  "emits": [{ "event": "ANSWERED", "scope": "external" }],
                  "listens": [{ "event": "ASK", "source": { "kind": "trait", "trait": "Pager" }, "triggers": "LOAD" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Invoice", {}]] }] } }
            ]
        }]
    }))
    .unwrap()
}

fn answered(dispatched: bool) -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "ANSWERED".to_string(),
            payload: None,
            source: Some(BusEventSource {
                orbital: Some("Board".to_string()),
                r#trait: Some("Fetcher".to_string()),
                dispatched: dispatched.then_some(true),
                ..Default::default()
            }),
        }],
        ..Default::default()
    }
}

#[test]
fn a_server_listener_a_client_step_reaches_in_the_fold_is_posted() {
    let applied = pager().apply_server_response(&answered(true), &HashSet::new()).unwrap();
    let legs: Vec<_> = applied
        .server_legs
        .iter()
        .filter(|r| r.leg.target_trait.as_deref() == Some("Fetcher"))
        .collect();
    assert_eq!(legs.len(), 1, "the ask a client step made in the fold reaches the host");
    assert_eq!(legs[0].leg.event, "LOAD");
    assert_eq!(serde_json::to_value(&legs[0].leg.payload).unwrap(), json!({ "page": 2 }));
}

/// The http client's shape: the host's `Client` hands bytes (`FRAME`) to the client-run `Framer`, whose `DRAINED`
/// lands on an arm that only emits `AFTER` to itself; `AFTER` needs the server. `deep` false: `AFTER` does nothing.
fn framed(deep: bool) -> EmbeddedKernel {
    let after = if deep { json!([["fetch", "Invoice", {}]]) } else { json!([]) };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "framing",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Wire",
            "entity": { "name": "Invoice", "persistence": "persistent", "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Client", "linkedEntity": "Invoice",
                  "emits": [{ "event": "FRAME", "scope": "external" }],
                  "listens": [{ "event": "DRAINED", "source": { "kind": "trait", "trait": "Framer" }, "triggers": "DRAINED" }],
                  "stateMachine": {
                    "states": [{ "name": "reading", "isInitial": true }],
                    "transitions": [
                        { "from": "reading", "to": "reading", "event": "DRAINED", "effects": [["emit", "AFTER", {}]] },
                        { "from": "reading", "to": "reading", "event": "AFTER", "effects": after }] } },
                { "name": "Framer", "dispatch": "client",
                  "emits": [{ "event": "DRAINED", "scope": "external" }],
                  "listens": [{ "event": "FRAME", "source": { "kind": "trait", "trait": "Client" }, "triggers": "RUN" }],
                  "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "RUN", "effects": [["emit", "DRAINED", {}]] }] } }
            ]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap()
}

fn host_framed() -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "FRAME".to_string(),
            payload: None,
            source: Some(BusEventSource {
                orbital: Some("Wire".to_string()),
                r#trait: Some("Client".to_string()),
                dispatched: Some(true),
                ..Default::default()
            }),
        }],
        ..Default::default()
    }
}

/// EXEC-DIST-10: the server trait a client-run step reaches is the leg when a deeper step of its cascade needs the
/// server; that deeper step is the host's cascade from it, never a leg of its own (the host's copy would never move).
#[test]
fn a_fold_posts_the_server_listener_a_client_step_reaches_when_only_its_own_later_step_needs_the_server() {
    let applied = framed(true).apply_server_response(&host_framed(), &HashSet::new()).unwrap();
    let legs: Vec<(String, Option<String>, Option<String>)> = applied
        .server_legs
        .iter()
        .map(|r| (r.leg.event.clone(), r.leg.target_trait.clone(), r.leg.source_trait.clone()))
        .collect();
    assert_eq!(legs, vec![("DRAINED".to_string(), Some("Client".to_string()), Some("Framer".to_string()))]);
}

/// G-CROSS-862: `Client` is server-run, so the hop the client-run `Framer` delivers to it is the host's to decide even when
/// its chain needs no server; the deeper step still rides that hop.
#[test]
fn control_a_fold_whose_reached_server_chain_needs_no_server_still_posts_the_hop() {
    let applied = framed(false).apply_server_response(&host_framed(), &HashSet::new()).unwrap();
    let legs: Vec<(String, Option<String>, Option<String>)> = applied
        .server_legs
        .iter()
        .map(|r| (r.leg.event.clone(), r.leg.target_trait.clone(), r.leg.source_trait.clone()))
        .collect();
    assert_eq!(legs, vec![("DRAINED".to_string(), Some("Client".to_string()), Some("Framer".to_string()))]);
}

#[test]
fn edge_the_second_ask_is_posted_though_the_dispatch_already_delivered_the_pair() {
    let already: HashSet<(String, String)> = std::iter::once(("Fetcher".to_string(), "LOAD".to_string())).collect();
    let applied = pager().apply_server_response(&answered(true), &already).unwrap();
    assert!(applied.server_legs.iter().any(|r| r.leg.target_trait.as_deref() == Some("Fetcher")));
}


/// The finder's second hop: `Find` (`[client]`) INIT emits MATCH; `Match` (server) answers RESOLVE; `Resolver`
/// (`[client]`, with or without an INIT arm) hears RESOLVE and starts resolving.
fn finder(resolver_init: bool) -> EmbeddedKernel {
    let mut resolver = vec![json!({ "from": "idle", "to": "resolving", "event": "RESOLVE", "effects": [] })];
    if resolver_init {
        resolver.push(json!({ "from": "idle", "to": "idle", "event": "INIT" }));
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "finder",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Finder",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Find", "linkedEntity": "Run", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "INIT", "effects": [["emit", "MATCH", {}]] }] } },
                { "name": "Match", "linkedEntity": "Run",
                  "listens": [{ "event": "MATCH", "triggers": "MATCH", "source": { "kind": "trait", "trait": "Find" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "resolving" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "resolving", "event": "MATCH", "effects": [["emit", "VM_RESOLVE", {}]] }] } },
                { "name": "Resolver", "linkedEntity": "Run", "dispatch": "client",
                  "listens": [{ "event": "VM_RESOLVE", "triggers": "RESOLVE", "source": { "kind": "trait", "trait": "Match" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "resolving" }],
                    "transitions": resolver } }
            ]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap()
}

/// The page mounts every trait and seeds those with a lifecycle arm, as a route's mount does (EXEC-ENDPOINT-3).
fn host_answered_resolve(k: &EmbeddedKernel, seeded: &[&str]) -> String {
    k.mount(["Find", "Match", "Resolver"].iter().map(|t| t.to_string()).collect()).unwrap();
    let seeds: Vec<orbital_core_runtime::effects::MountSeed> = seeded
        .iter()
        .map(|t| orbital_core_runtime::effects::MountSeed { r#trait: t.to_string(), event: orbital_core_runtime::effects::LifecycleEvent::Init })
        .collect();
    k.dispatch_mount(&seeds, None, Value::Null).unwrap();
    let answer = EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "VM_RESOLVE".to_string(),
            payload: None,
            source: Some(BusEventSource { orbital: Some("Finder".to_string()), r#trait: Some("Match".to_string()), ..Default::default() }),
        }],
        ..Default::default()
    };
    k.apply_server_response(&answer, &HashSet::new()).unwrap();
    k.get_state("Resolver", None)
}

/// EXEC-DIST-4 + EXEC-SEED-2: a host answer's emit from a server trait reaches a mounted client-only listener, whether or
/// not it declares an INIT arm.
#[test]
fn a_host_emit_reaches_a_client_only_listener_with_no_init_arm() {
    assert_eq!(host_answered_resolve(&finder(false), &["Find", "Match"]), "resolving");
}

#[test]
fn control_a_host_emit_reaches_a_client_only_listener_with_an_init_arm() {
    assert_eq!(host_answered_resolve(&finder(true), &["Find", "Match", "Resolver"]), "resolving");
}

/// G-CROSS-438: `Figures` (`[client]`) zeroes its count on INIT and takes the loaded count from `FIGURES_READ`, which the server
/// trait `Fetcher` emits from its own INIT.
fn figures() -> EmbeddedKernel {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "home",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "Figure", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number" }] },
            "traits": [
                { "name": "Figures", "linkedEntity": "Figure", "dispatch": "client",
                  "listens": [{ "event": "FIGURES_READ", "triggers": "ITEMS_LOADED", "source": { "kind": "trait", "trait": "Fetcher" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "zeroed" }, { "name": "loaded" }],
                    "transitions": [
                        { "from": "idle", "to": "zeroed", "event": "INIT", "effects": [["set", "@entity.count", 0]] },
                        { "from": "loaded", "to": "zeroed", "event": "INIT", "effects": [["set", "@entity.count", 0]] },
                        { "from": "idle", "to": "loaded", "event": "ITEMS_LOADED", "effects": [["set", "@entity.count", "@payload.count"]] },
                        { "from": "zeroed", "to": "loaded", "event": "ITEMS_LOADED", "effects": [["set", "@entity.count", "@payload.count"]] }] } },
                { "name": "Fetcher", "linkedEntity": "Figure",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "FIGURES_READ", { "count": 3 }]] }] } }
            ]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap()
}

fn host_read() -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "FIGURES_READ".to_string(),
            payload: Some(from_json_value(&json!({ "count": 3 })).unwrap()),
            source: Some(BusEventSource { orbital: Some("Home".to_string()), r#trait: Some("Fetcher".to_string()), ..Default::default() }),
        }],
        ..Default::default()
    }
}

fn init_seed(t: &str) -> orbital_core_runtime::effects::MountSeed {
    orbital_core_runtime::effects::MountSeed { r#trait: t.to_string(), event: orbital_core_runtime::effects::LifecycleEvent::Init }
}

fn figures_after(first: &[&str], then: &[&str]) -> String {
    let k = figures();
    k.mount(["Figures", "Fetcher"].iter().map(|t| t.to_string()).collect()).unwrap();
    let run = |names: &[&str]| {
        let seeds: Vec<_> = names.iter().map(|t| init_seed(t)).collect();
        k.dispatch_mount(&seeds, None, Value::Null).unwrap();
    };
    run(first);
    k.apply_server_response(&host_read(), &HashSet::new()).unwrap();
    run(then);
    k.get_state("Figures", None)
}

/// EXEC-SEED-2 on the client kernel: the host's answer reaches a mounted `[client]` trait only after its own INIT, so INIT never
/// overwrites the loaded count (the answer here lands before `Figures` has been seeded).
#[test]
fn a_host_emit_that_lands_before_the_client_traits_init_is_held_until_that_init_has_run() {
    assert_eq!(figures_after(&["Fetcher"], &["Figures"]), "loaded");
}

#[test]
fn control_a_host_emit_that_lands_after_the_client_traits_init_is_delivered_at_once() {
    assert_eq!(figures_after(&["Figures", "Fetcher"], &[]), "loaded");
}
