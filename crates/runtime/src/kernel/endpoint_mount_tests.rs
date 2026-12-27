use orbital_core_base::json_value::from_json_value;
use super::*;
use crate::entity_source::InMemoryEntityCache;
use orbital_core_base::protocols::ProtocolSide;

fn trait_json(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
        }
    })
}

fn kernel(pages: serde_json::Value, traits: &[&str]) -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits.iter().map(|t| trait_json(t)).collect::<Vec<_>>(),
            "pages": pages
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn names(seeds: Vec<crate::effects::response::MountSeed>) -> Vec<String> {
    assert!(seeds.iter().all(|s| s.event == crate::effects::response::LifecycleEvent::Init));
    seeds.into_iter().map(|s| s.r#trait).collect()
}

fn app() -> Arc<RuntimeKernel> {
    kernel(
        serde_json::json!([
            { "name": "Home", "path": "/", "traits": [{ "ref": "RouteT" }] },
            { "name": "Other", "path": "/other", "traits": [{ "ref": "OtherT" }] },
            { "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "HttpT" }] },
            { "name": "Mcp", "path": "", "protocol": "stdio", "traits": [{ "ref": "StdioT" }] },
            { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "BootT" }] }
        ]),
        &["RouteT", "OtherT", "HttpT", "StdioT", "BootT", "Orphan"],
    )
}

fn lifecycle_kernel() -> Arc<RuntimeKernel> {
    let with = |name: &str, event: &str| serde_json::json!({
        "name": name,
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": event, "effects": [] }]
        }
    });
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [with("Inits", "INIT"), with("Loads", "LOAD"), with("Mounts", "$MOUNT"), with("Deaf", "GO")],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Inits" }, { "ref": "Loads" }, { "ref": "Mounts" }, { "ref": "Deaf" }] }]
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

#[test]
fn each_mount_seed_carries_the_first_lifecycle_event_its_trait_handles() {
    use crate::effects::response::LifecycleEvent;
    let seeds: Vec<(String, LifecycleEvent)> =
        lifecycle_kernel().program_turn().route_mounts("/").into_iter().map(|s| (s.r#trait, s.event)).collect();
    assert_eq!(
        seeds,
        [
            ("Inits".to_string(), LifecycleEvent::Init),
            ("Loads".to_string(), LifecycleEvent::Load),
            ("Mounts".to_string(), LifecycleEvent::Mount),
        ],
        "a trait that handles no lifecycle event is not seeded"
    );
}

#[test]
fn the_server_host_boots_the_http_and_boot_traits() {
    assert_eq!(names(app().program_turn().boot_mounts(ProtocolSide::Server)), ["HttpT", "BootT"]);
}

#[test]
fn the_process_host_boots_the_stdio_and_boot_traits() {
    assert_eq!(names(app().program_turn().boot_mounts(ProtocolSide::Process)), ["StdioT", "BootT"]);
}

#[test]
fn a_route_trait_never_boots_and_the_client_side_has_no_start_mounts() {
    let k = app();
    for side in [ProtocolSide::Server, ProtocolSide::Process, ProtocolSide::Start] {
        assert!(!names(k.program_turn().boot_mounts(side)).contains(&"RouteT".to_string()), "{side:?}");
    }
    assert!(k.program_turn().boot_mounts(ProtocolSide::Client).is_empty());
}

#[test]
fn a_route_mounts_only_that_routes_traits() {
    let k = app();
    assert_eq!(names(k.program_turn().route_mounts("/")), ["RouteT"]);
    assert_eq!(names(k.program_turn().route_mounts("/other")), ["OtherT"]);
    assert!(k.program_turn().route_mounts("/missing").is_empty());
}

#[test]
fn a_trait_on_no_page_is_in_neither() {
    let k = app();
    let mut all = names(k.program_turn().boot_mounts(ProtocolSide::Server));
    all.extend(names(k.program_turn().boot_mounts(ProtocolSide::Process)));
    all.extend(names(k.program_turn().route_mounts("/")));
    all.extend(names(k.program_turn().route_mounts("/other")));
    assert!(!all.contains(&"Orphan".to_string()));
}

#[test]
fn a_trait_listed_on_two_boot_pages_mounts_once() {
    let k = kernel(
        serde_json::json!([
            { "name": "A", "path": "", "protocol": "boot", "traits": [{ "ref": "T" }] },
            { "name": "B", "path": "", "protocol": "http", "traits": [{ "ref": "T" }] }
        ]),
        &["T"],
    );
    assert_eq!(names(k.program_turn().boot_mounts(ProtocolSide::Server)), ["T"]);
}

fn composer_kernel(child_reads_payload: bool) -> Arc<RuntimeKernel> {
    composer_kernel_with(child_reads_payload, serde_json::json!("@trait.Child"))
}

fn composer_kernel_with(child_reads_payload: bool, embed: serde_json::Value) -> Arc<RuntimeKernel> {
    let page_traits = serde_json::json!([{ "ref": "Host" }, { "ref": "Child" }]);
    let child_effect = if child_reads_payload {
        serde_json::json!(["render-ui", "main", { "type": "text", "content": "@callsitePayload.label" }])
    } else {
        serde_json::json!(["render-ui", "main", { "type": "text", "content": "plain" }])
    };
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }, { "name": "open", "type": "boolean" }] },
            "traits": [
                { "name": "Host", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                        { "from": "idle", "to": "idle", "event": "SHOW",
                          "effects": [["render-ui", "main", { "type": "stack", "children": [embed] }]] }] } },
                { "name": "Child", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [child_effect] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": page_traits }]
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

#[test]
fn an_embedded_child_reading_its_composers_payload_is_left_out_of_the_route_mounts() {
    assert_eq!(names(composer_kernel(true).program_turn().route_mounts("/")), ["Host"]);
}

#[test]
fn control_an_ungated_embedded_child_still_mounts_with_the_page() {
    assert_eq!(names(composer_kernel_with(false, serde_json::json!("@trait.Child")).program_turn().route_mounts("/")), ["Host", "Child"]);
}

#[test]
fn control_an_embedded_child_that_reads_no_payload_mounts_with_the_page() {
    assert_eq!(names(composer_kernel(false).program_turn().route_mounts("/")), ["Host", "Child"]);
}

#[test]
fn control_a_child_its_composer_has_composed_is_mounted_again() {
    let kernel = composer_kernel(true);
    kernel.program_turn().set_composed("Child", crate::process_result::RUNTIME_SINGLETON, Some(super::dispatch_scope::Composed { payload: Value::object(ValueMap::default()), rows: None }));
    assert_eq!(names(kernel.program_turn().route_mounts("/")), ["Host", "Child"]);
}

#[test]
fn a_traits_embedded_refs_are_read_once_at_registration_and_walked_from_the_registry() {
    let kernel = composer_kernel(true);
    let refs = kernel.program().embedded_trait_refs.clone();
    assert_eq!(refs.get("Host").map(|r| r.as_slice()), Some(&["Child".to_string()][..]));
    assert_eq!(refs.get("Child").map(|r| r.len()), Some(0), "control: a trait that embeds nothing has an empty entry");
    drop(refs);
    assert_eq!(kernel.trait_refs_from(&["Host".to_string()]), ["Child"]);
    assert!(kernel.trait_refs_from(&["Missing".to_string()]).is_empty(), "edge: an unregistered root refers to nothing");
}

fn paged() -> Arc<RuntimeKernel> {
    kernel(
        serde_json::json!([
            { "name": "Home", "path": "/", "isInitial": true, "traits": [{ "ref": "RouteT" }] },
            { "name": "Other", "path": "/other/:id", "traits": [{ "ref": "OtherT" }] },
            { "name": "Gone", "path": "/gone", "isNotFound": true, "traits": [{ "ref": "HttpT" }] },
            { "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "StdioT" }] }
        ]),
        &["RouteT", "OtherT", "HttpT", "StdioT"],
    )
}

#[test]
fn page_circuit_without_page_or_route_is_the_initial_page() {
    let c = paged().program_turn().page_circuit(None, None).unwrap();
    assert_eq!(c.page.as_deref(), Some("Home"));
    assert_eq!(c.route.as_deref(), Some("/"));
    assert!(!c.not_found);
    assert_eq!(names(c.mounts), ["RouteT"]);
    assert_eq!(c.orbital_by_trait.get("RouteT").map(String::as_str), Some("Main"));
}

#[test]
fn page_circuit_named_page_wins_over_the_route() {
    let c = paged().program_turn().page_circuit(Some("Other"), Some("/")).unwrap();
    assert_eq!(c.page.as_deref(), Some("Other"));
    assert_eq!(names(c.mounts), ["OtherT"]);
}

#[test]
fn page_circuit_matches_a_route_with_the_kernels_route_matcher() {
    let k = paged();
    let c = k.program_turn().page_circuit(None, Some("/other/7")).unwrap();
    assert_eq!(c.page.as_deref(), Some("Other"));
    assert_eq!(c.route.as_deref(), Some("/other/7"));
    assert!(!c.not_found);
    assert_eq!(c.mounts, k.program_turn().route_mounts("/other/:id"));
    assert_eq!(c.mounts, k.program_turn().route_mounts("/other/7"));
}

#[test]
fn page_circuit_unmatched_route_is_the_not_found_page() {
    let k = paged();
    let c = k.program_turn().page_circuit(None, Some("/nope")).unwrap();
    assert!(c.not_found);
    assert_eq!(c.page.as_deref(), Some("Gone"));
    assert_eq!(c.mounts, k.program_turn().route_mounts("/gone"));
}

#[test]
fn page_circuit_unmatched_route_without_a_not_found_page_has_no_page() {
    let c = app().program_turn().page_circuit(None, Some("/nope")).unwrap();
    assert!(c.not_found);
    assert_eq!(c.page, None);
    assert!(c.mounts.is_empty());
}

#[test]
fn page_circuit_unknown_or_protocol_page_name_is_an_error() {
    assert_eq!(paged().program_turn().page_circuit(Some("Nope"), None), Err("unknown page: Nope".to_string()));
    assert_eq!(paged().program_turn().page_circuit(Some("Api"), None), Err("unknown page: Api".to_string()));
}

#[test]
fn page_circuit_unknown_trait_owner_is_an_error() {
    let k = kernel(
        serde_json::json!([{ "name": "Home", "path": "/", "isInitial": true, "traits": [{ "ref": "Ghost" }] }]),
        &["RouteT"],
    );
    assert_eq!(k.program_turn().page_circuit(None, None), Err("unknown trait: Ghost".to_string()));
}

fn embed_kernel(host_embeds: bool) -> Arc<RuntimeKernel> {
    let host = serde_json::json!({
        "name": "Host",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", if host_embeds { "@trait.Child" } else { "none" }]] }]
        }
    });
    let mid = serde_json::json!({
        "name": "Child",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", "@trait.Leaf"]] }]
        }
    });
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [host, mid, trait_json("Leaf")],
            "pages": [{ "name": "Home", "path": "/", "isInitial": true, "traits": [{ "ref": "Host" }] }]
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

#[test]
fn page_circuit_reports_the_traits_a_page_trait_embeds_transitively() {
    let c = embed_kernel(true).program_turn().page_circuit(None, None).unwrap();
    assert_eq!(c.embedded, ["Child", "Leaf"]);
    for t in ["Host", "Child", "Leaf"] {
        assert_eq!(c.orbital_by_trait.get(t).map(String::as_str), Some("Main"), "{t}");
    }
}

#[test]
fn placed_and_mounted_traits_start_from_the_pages_listed_traits() {
    let k = embed_kernel(true);
    let mut listed: Vec<String> = Vec::new();
    k.each_inline_page(|page| listed.extend(page.listed_traits().map(str::to_string)));
    assert_eq!(listed, ["Host"]);
    let all = ["Host", "Child", "Leaf"].map(str::to_string);
    assert_eq!(k.placed_by_route_page(), [("Home".to_string(), all.to_vec())]);
    assert_eq!(names(k.program_turn().route_mounts("/")), all);
    let bare = kernel(serde_json::json!([{ "name": "Bare", "path": "/" }]), &["T"]);
    assert_eq!(bare.placed_by_route_page(), [("Bare".to_string(), Vec::new())], "control: a page with no traits");
    assert!(bare.program_turn().route_mounts("/").is_empty());
}

#[test]
fn page_circuit_without_an_embed_has_no_embedded_traits() {
    let c = embed_kernel(false).program_turn().page_circuit(None, None).unwrap();
    assert!(c.embedded.is_empty());
    assert_eq!(c.orbital_by_trait.len(), 1);
}

#[test]
fn page_circuit_without_page_or_route_and_no_initial_page_is_the_first_route_page() {
    let c = app().program_turn().page_circuit(None, None).unwrap();
    assert_eq!(c.page.as_deref(), Some("Home"));
    assert_eq!(c.route.as_deref(), Some("/"));
    assert!(!c.not_found);
    assert_eq!(names(c.mounts), ["RouteT"]);
}

#[test]
fn page_circuit_initial_page_wins_over_the_first_page() {
    let k = kernel(
        serde_json::json!([
            { "name": "First", "path": "/", "traits": [{ "ref": "A" }] },
            { "name": "Second", "path": "/two", "isInitial": true, "traits": [{ "ref": "B" }] }
        ]),
        &["A", "B"],
    );
    let c = k.program_turn().page_circuit(None, None).unwrap();
    assert_eq!(c.page.as_deref(), Some("Second"));
    assert_eq!(c.route.as_deref(), Some("/two"));
}

#[test]
fn page_circuit_first_page_is_declaration_order_not_name_order() {
    let k = kernel(
        serde_json::json!([
            { "name": "Zeta", "path": "/z", "traits": [{ "ref": "A" }] },
            { "name": "Alpha", "path": "/a", "traits": [{ "ref": "B" }] }
        ]),
        &["A", "B"],
    );
    assert_eq!(k.program_turn().page_circuit(None, None).unwrap().page.as_deref(), Some("Zeta"));
}

#[test]
fn page_circuit_embedded_by_includes_a_page_listed_trait_another_page_trait_embeds() {
    let c = embed_kernel(true).program_turn().page_circuit(None, None).unwrap();
    assert_eq!(c.embedded_by, ["Child", "Leaf"]);
}

#[test]
fn page_circuit_embedded_by_names_a_page_listed_trait_a_sibling_references() {
    let host = serde_json::json!({
        "name": "Host",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", "@trait.Child"]] }]
        }
    });
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [host, trait_json("Child")],
            "pages": [{ "name": "Home", "path": "/", "isInitial": true, "traits": [{ "ref": "Host" }, { "ref": "Child" }] }]
        }]
    })))
    .unwrap();
    let k = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    k.register_schema(schema).unwrap();
    let c = k.program_turn().page_circuit(None, None).unwrap();
    assert_eq!(c.embedded_by, ["Child"]);
    assert!(c.embedded.is_empty());
}

fn relation_to(name: &str, entity: &str) -> serde_json::Value {
    serde_json::json!({ "name": name, "type": "relation", "relation": { "entity": entity, "cardinality": "one" } })
}

fn entity_json(name: &str, relations: &[(&str, &str)]) -> serde_json::Value {
    let mut fields = vec![serde_json::json!({ "name": "id", "type": "string" })];
    fields.extend(relations.iter().map(|(field, to)| relation_to(field, to)));
    serde_json::json!({ "name": name, "fields": fields })
}

fn linked_trait(name: &str, entity: &str, effects: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "name": name, "linkedEntity": entity,
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }]
        }
    })
}

/// One orbital per entity; the pages bind traits by name.
fn entity_kernel(orbitals: serde_json::Value) -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema =
        from_json_value(&(serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": orbitals }))).unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

#[test]
fn page_circuit_entities_are_the_linked_entities_and_their_declared_relations_transitively() {
    let k = entity_kernel(serde_json::json!([
        { "name": "Orders", "entity": entity_json("Order", &[("customerId", "Customer")]),
          "traits": [linked_trait("OrderList", "Order", serde_json::json!([]))],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "OrderList" }] }] },
        { "name": "Customers", "entity": entity_json("Customer", &[("regionId", "Region")]), "traits": [] },
        { "name": "Regions", "entity": entity_json("Region", &[]), "traits": [] },
        { "name": "Unrelated", "entity": entity_json("Audit", &[]), "traits": [] }
    ]));
    let c = k.program_turn().page_circuit(None, Some("/")).unwrap();
    assert_eq!(c.entities, ["Customer", "Order", "Region"]);
    assert_eq!(c.traits, ["OrderList"]);
}

#[test]
fn page_circuit_entities_include_the_embedded_traits_entities() {
    let host = serde_json::json!({
        "name": "Host", "linkedEntity": "Order",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Child"] }]] }] }
    });
    let k = entity_kernel(serde_json::json!([
        { "name": "Orders", "entity": entity_json("Order", &[]), "traits": [host, linked_trait("Child", "Note", serde_json::json!([]))],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Host" }] }] },
        { "name": "Notes", "entity": entity_json("Note", &[]), "traits": [] }
    ]));
    let c = k.program_turn().page_circuit(None, Some("/")).unwrap();
    assert_eq!(c.embedded, ["Child"]);
    assert_eq!(c.traits, ["Host", "Child"]);
    assert_eq!(c.entities, ["Note", "Order"]);
}

#[test]
fn edge_a_relation_cycle_ends_where_it_closes_and_a_self_relation_is_listed_once() {
    let k = entity_kernel(serde_json::json!([
        { "name": "Teams", "entity": entity_json("Team", &[("leadId", "User"), ("parentId", "Team")]),
          "traits": [linked_trait("TeamList", "Team", serde_json::json!([]))],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "TeamList" }] }] },
        { "name": "Users", "entity": entity_json("User", &[("teamId", "Team")]), "traits": [] }
    ]));
    assert_eq!(k.program_turn().page_circuit(None, Some("/")).unwrap().entities, ["Team", "User"]);
}

fn fetching_kernel(effects: serde_json::Value) -> Arc<RuntimeKernel> {
    entity_kernel(serde_json::json!([
        { "name": "Orders", "entity": entity_json("Order", &[]),
          "traits": [linked_trait("OrderList", "Order", effects)],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "OrderList" }] }] },
        { "name": "Audits", "entity": entity_json("Audit", &[("reviewerId", "Reviewer")]), "traits": [] },
        { "name": "Reviewers", "entity": entity_json("Reviewer", &[]), "traits": [] }
    ]))
}

#[test]
fn an_entity_a_page_trait_fetches_is_a_page_entity_with_its_relations() {
    let k = fetching_kernel(serde_json::json!([["fetch", "Audit"]]));
    assert_eq!(k.program_turn().page_circuit(None, Some("/")).unwrap().entities, ["Audit", "Order", "Reviewer"]);
}

#[test]
fn edge_a_fetch_nested_in_a_compound_effect_counts() {
    let k = fetching_kernel(serde_json::json!([["when", true, ["fetch", "Audit"]]]));
    assert_eq!(k.program_turn().page_circuit(None, Some("/")).unwrap().entities, ["Audit", "Order", "Reviewer"]);
}

#[test]
fn control_a_fetch_of_no_declared_entity_or_a_computed_name_adds_nothing() {
    for effects in [serde_json::json!([["fetch", "Ghost"]]), serde_json::json!([["fetch", "@config.target"]])] {
        let k = fetching_kernel(effects.clone());
        assert_eq!(k.program_turn().page_circuit(None, Some("/")).unwrap().entities, ["Order"], "{effects}");
    }
}

#[test]
fn control_a_page_with_no_match_has_no_traits_or_entities() {
    let c = app().program_turn().page_circuit(None, Some("/nope")).unwrap();
    assert!(c.traits.is_empty() && c.entities.is_empty());
}

/// Boot listens for `$MOUNT` and persists a Note when the page and route it announces are the ones asked for;
/// Reader is a route trait whose INIT runs after it.
fn mount_listener_kernel() -> Arc<RuntimeKernel> {
    let boot = serde_json::json!({
        "name": "Boot", "linkedEntity": "Note",
        "listens": [{ "event": "$MOUNT", "triggers": "SEED_PAGE" }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "seeded" }],
            "transitions": [{
                "from": "idle", "to": "seeded", "event": "SEED_PAGE",
                "guard": ["and", ["=", "@payload.page", "Home"], ["=", "@payload.route", "/"]],
                "effects": [["persist", "create", "Note", {}]]
            }]
        }
    });
    let bystander = serde_json::json!({
        "name": "Bystander", "linkedEntity": "Note",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "SEED_PAGE" }]
        }
    });
    entity_kernel(serde_json::json!([{
        "name": "Main", "entity": entity_json("Note", &[]),
        "traits": [boot, bystander, linked_trait("Reader", "Note", serde_json::json!([["fetch", "Note"]]))],
        "pages": [
            { "name": "Home", "path": "/", "traits": [{ "ref": "Reader" }] },
            { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Boot" }, { "ref": "Bystander" }] }
        ]
    }]))
}

fn ran(outcomes: &[(String, ProcessEventResult)]) -> Vec<String> {
    outcomes
        .iter()
        .filter(|(_, r)| r.executed)
        .map(|(t, r)| format!("{t}:{}", r.event.clone().unwrap_or_default()))
        .collect()
}

#[test]
fn a_route_mount_delivers_mount_with_the_page_payload_to_the_listening_trait_before_the_seeds() {
    let k = mount_listener_kernel();
    let outcomes = k.program_turn().dispatch_route_mount(Some("/"), &k.program_turn().route_mounts("/"), None, Value::Null).unwrap();
    assert_eq!(ran(&outcomes), ["Boot:SEED_PAGE", "Reader:INIT"], "the listener settles before the route's own INIT");
    assert_eq!(k.program_turn().get_state("Boot", None).map(|s| s.current_state).as_deref(), Some("seeded"), "the payload named page and route");
}

#[test]
fn control_a_trait_without_the_listen_gets_nothing_and_a_batch_naming_no_route_delivers_no_mount() {
    let k = mount_listener_kernel();
    let outcomes = k.program_turn().dispatch_route_mount(Some("/"), &k.program_turn().route_mounts("/"), None, Value::Null).unwrap();
    assert!(!outcomes.iter().any(|(t, _)| t == "Bystander"));
    let k = mount_listener_kernel();
    let outcomes = k.program_turn().dispatch_mount(&k.program_turn().route_mounts("/"), None, Value::Null).unwrap();
    assert_eq!(ran(&outcomes), ["Reader:INIT"]);
    assert_eq!(k.program_turn().get_state("Boot", None).map(|s| s.current_state), None, "Boot was never touched");
}

#[test]
fn edge_a_route_no_page_matches_delivers_no_mount() {
    let k = mount_listener_kernel();
    let outcomes = k.program_turn().dispatch_route_mount(Some("/nope"), &k.program_turn().route_mounts("/"), None, Value::Null).unwrap();
    assert_eq!(ran(&outcomes), ["Reader:INIT"]);
}

// EXEC-SEED-7: a route mount's `$MOUNT` carries the page's declared ancestors, its declared label, and the crumb of the
// navigate that opened the route, so a std atom can keep the navigation trail without the host deciding.

fn nav_mount_kernel() -> Arc<RuntimeKernel> {
    let watcher = serde_json::json!({
        "name": "Trail", "linkedEntity": "Note",
        "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "SEEN" }]
        }
    });
    entity_kernel(serde_json::json!([{
        "name": "Main", "entity": entity_json("Note", &[]),
        "traits": [watcher, linked_trait("Reader", "Note", serde_json::json!([["fetch", "Note"]]))],
        "pages": [
            { "name": "Home", "path": "/", "traits": [{ "ref": "Reader" }] },
            { "name": "Docs", "path": "/docs", "label": "Documents", "traits": [{ "ref": "Reader" }] },
            { "name": "Doc", "path": "/docs/:id", "traits": [{ "ref": "Reader" }] }
        ]
    }]))
}

fn nav_mount_kernel_unlabeled() -> Arc<RuntimeKernel> {
    entity_kernel(serde_json::json!([{
        "name": "Main", "entity": entity_json("Note", &[]),
        "traits": [{
            "name": "Trail", "linkedEntity": "Note",
            "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SEEN" }] }
        }, linked_trait("Reader", "Note", serde_json::json!([["fetch", "Note"]]))],
        "pages": [
            { "name": "Docs", "path": "/docs", "traits": [{ "ref": "Reader" }] },
            { "name": "Doc", "path": "/docs/:id", "traits": [{ "ref": "Reader" }] }
        ]
    }]))
}

fn mount_payload(k: &RuntimeKernel, route: &str, crumb: Option<&str>) -> serde_json::Value {
    let items = k.program_turn().route_mount_deliveries(route, crumb).unwrap();
    assert_eq!(items.len(), 1, "one listener, one delivery");
    serde_json::to_value(items[0].payload.as_ref()).unwrap()
}

#[test]
fn a_route_mounts_mount_carries_the_ancestors_the_label_and_the_crumb() {
    let k = nav_mount_kernel();
    let p = mount_payload(&k, "/docs/7", Some("Seven"));
    assert_eq!(p["ancestors"], serde_json::json!([{ "path": "/docs", "page": "Docs", "label": "Documents" }]), "an ancestor carries its declared label");
    assert_eq!(p["crumb"], "Seven");
    let p = mount_payload(&k, "/docs", Some("Mine"));
    assert_eq!(p["label"], "Documents");
    assert_eq!(p["crumb"], "Mine");
}

#[test]
fn control_a_root_path_has_no_ancestors_a_page_without_a_label_has_none_and_no_crumb_is_absent() {
    let k = nav_mount_kernel();
    let p = mount_payload(&k, "/", None);
    assert_eq!(p["ancestors"], serde_json::json!([]), "a root path has no ancestors");
    assert!(mount_payload(&k, "/docs/7", None)["ancestors"][0].get("label").is_some());
    assert!(mount_payload(&nav_mount_kernel_unlabeled(), "/docs/7", None)["ancestors"][0].get("label").is_none(), "an ancestor page with no label has none");
    let p = mount_payload(&k, "/docs/7", None);
    assert!(p.get("label").is_none(), "a page that declares no label has no label key, never a guessed one");
    assert!(p.get("crumb").is_none(), "a mount not opened by a crumbed navigate has no crumb");
    let p = mount_payload(&k, "/docs/7", Some(""));
    assert!(p.get("crumb").is_none(), "an empty crumb is no crumb");
    assert_eq!(p["page"], "Doc");
}

#[test]
fn a_crumbed_route_mount_runs_the_listener_and_the_plain_dispatch_stays_crumbless() {
    let k = nav_mount_kernel();
    let outcomes = k.program_turn().dispatch_route_mount_crumbed(Some("/docs/7"), Some("Seven"), &k.program_turn().route_mounts("/docs/7"), None, Value::Null).unwrap();
    assert_eq!(ran(&outcomes), ["Trail:SEEN", "Reader:INIT"]);
    let k = nav_mount_kernel();
    let outcomes = k.program_turn().dispatch_route_mount(Some("/docs/7"), &k.program_turn().route_mounts("/docs/7"), None, Value::Null).unwrap();
    assert_eq!(ran(&outcomes), ["Trail:SEEN", "Reader:INIT"]);
}

// H1 (G-ORBITAL-SHELL-TYPESCRIPT-106, -107): the kernel's `page_circuit` is the one answer for routing and access, so
// the web shell's route matcher, nav-stack seed and page-access gate can go. The red tests read the circuit as JSON so
// they compile before the fields exist; run them with `-- --ignored`.

fn circuit_json(c: &super::page_circuit::PageCircuit) -> serde_json::Value {
    serde_json::to_value(c).unwrap()
}

fn nested_paged() -> Arc<RuntimeKernel> {
    kernel(
        serde_json::json!([
            { "name": "Home", "path": "/", "isInitial": true, "traits": [{ "ref": "RouteT" }] },
            { "name": "Docs", "path": "/docs", "traits": [{ "ref": "OtherT" }] },
            { "name": "Doc", "path": "/docs/:id", "traits": [{ "ref": "HttpT" }] }
        ]),
        &["RouteT", "OtherT", "HttpT"],
    )
}

#[test]
#[ignore = "red by design: G-ORBITAL-SHELL-TYPESCRIPT-106 (the circuit does not yet carry the matched route's params; the web shell re-matches with matchPath)"]
fn g_orbital_shell_typescript_106_page_circuit_carries_the_matched_routes_params() {
    let c = circuit_json(&paged().program_turn().page_circuit(None, Some("/other/7")).unwrap());
    assert_eq!(c["params"], serde_json::json!({ "id": "7" }));
    let c = circuit_json(&paged().program_turn().page_circuit(None, Some("/")).unwrap());
    assert_eq!(c["params"], serde_json::json!({}), "a route with no params answers an empty map, never an absent one");
}

#[test]
fn g_orbital_shell_typescript_106_page_circuit_names_the_declared_ancestor_pages_of_the_path() {
    let c = circuit_json(&nested_paged().program_turn().page_circuit(None, Some("/docs/7")).unwrap());
    assert_eq!(
        c["ancestors"],
        serde_json::json!([{ "path": "/docs", "page": "Docs" }]),
        "every declared page whose pattern matches a strict non-root prefix of the path, shallowest first (the root is not a crumb, as navStack.ts seeds today)"
    );
    let c = circuit_json(&nested_paged().program_turn().page_circuit(None, Some("/")).unwrap());
    assert_eq!(c["ancestors"], serde_json::json!([]), "control: a root path has no ancestors");
    let c = circuit_json(&nested_paged().program_turn().page_circuit(None, Some("/docs")).unwrap());
    assert_eq!(c["ancestors"], serde_json::json!([]), "control: a one-segment path has no ancestors");
    let c = circuit_json(&nested_paged().program_turn().page_circuit(Some("Doc"), None).unwrap());
    assert_eq!(c["ancestors"], serde_json::json!([]), "control: a page named with no route has no ancestors");
}

fn gated() -> Arc<RuntimeKernel> {
    let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "site": { "signIn": "/login" },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": (["Open", "Mine", "Login"].iter().map(|t| trait_json(t)).collect::<Vec<_>>()),
            "pages": [
                { "name": "Home", "path": "/", "isInitial": true, "access": "public", "traits": [{ "ref": "Open" }] },
                { "name": "Account", "path": "/account/:id", "access": "authenticated", "traits": [{ "ref": "Mine" }] },
                { "name": "Login", "path": "/login", "access": "public", "traits": [{ "ref": "Login" }] }
            ]
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

#[test]
fn g_orbital_shell_typescript_107_an_anonymous_session_is_denied_an_authenticated_page_and_mounts_nothing() {
    let k = gated();
    let c = k.program_turn().page_circuit(None, Some("/account/42")).unwrap();
    assert!(c.mounts.is_empty(), "EXEC-ENDPOINT-3: a route's traits mount behind the page's access");
    assert_eq!(
        circuit_json(&c)["access"],
        serde_json::json!({ "verdict": "denied", "signIn": "/login", "returnTo": "/account/42" })
    );
}

#[test]
fn g_orbital_shell_typescript_107_the_circuit_says_admitted_for_a_signed_in_viewer_and_a_public_page() {
    let k = gated();
    k.program_turn().bind_test_identity(from_json_value(&(serde_json::json!({ "id": "u1" }))).unwrap());
    let c = circuit_json(&k.program_turn().page_circuit(None, Some("/account/42")).unwrap());
    assert_eq!(c["access"], serde_json::json!({ "verdict": "admitted", "viewer": "u1" }));
    let anonymous = gated();
    let c = circuit_json(&anonymous.program_turn().page_circuit(None, Some("/")).unwrap());
    assert_eq!(c["access"], serde_json::json!({ "verdict": "admitted" }), "a public page admits whoever asks");
}

#[test]
fn control_g_orbital_shell_typescript_107_a_signed_in_viewer_mounts_the_authenticated_page_today() {
    let k = gated();
    k.program_turn().bind_test_identity(from_json_value(&(serde_json::json!({ "id": "u1" }))).unwrap());
    let c = k.program_turn().page_circuit(None, Some("/account/42")).unwrap();
    assert_eq!(c.page.as_deref(), Some("Account"));
    assert_eq!(names(c.mounts), ["Mine"]);
}

fn client_trait_asking_a_boot_orbital(effect: serde_json::Value) -> Arc<RuntimeKernel> {
    let collector = Arc::new(crate::server_leg::ServerLegCollector::new());
    let config = KernelConfig {
        environment: RuntimeEnvironment::Client,
        delegate: Some(collector as Arc<dyn crate::effects::executor::EffectDelegate>),
        ..KernelConfig::new(crate::support::SCHEDULER)
    };
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Files", "listen": {
            "event": "ASK", "triggers": "ASK", "source": { "kind": "orbital", "orbital": "Main", "trait": "Win" }
        } }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Win",
                "linkedEntity": "Note",
                "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [effect] }]
                },
                "emits": [{ "event": "ASK" }, { "event": "NOTE" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Win" }] }]
        }]
    })))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        config,
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

// G-CROSS-517 (EXEC-DIST-10): a `[client]` trait's emit that only a boot orbital the client program leaves out hears is posted as a leg.
#[test]
fn g_cross_517_a_client_traits_init_emit_heard_only_by_a_boot_orbital_leaves_as_a_leg() {
    let kernel = client_trait_asking_a_boot_orbital(serde_json::json!(["emit", "ASK", {}]));
    let dispatch = kernel.program_turn().dispatch_with_server_leg("Main", "Win", None, "INIT", Value::Null, Some("tab")).unwrap();
    assert_eq!(dispatch.server_legs.len(), 1, "the INIT that emits ASK replays on the host");
    assert_eq!(dispatch.server_legs[0].event, "INIT");
    assert_eq!(dispatch.server_legs[0].target_trait.as_deref(), Some("Win"));
}

#[test]
fn control_g_cross_517_a_client_traits_init_emit_nobody_off_the_client_hears_posts_nothing() {
    let kernel = client_trait_asking_a_boot_orbital(serde_json::json!(["emit", "NOTE", {}]));
    let dispatch = kernel.program_turn().dispatch_with_server_leg("Main", "Win", None, "INIT", Value::Null, Some("tab")).unwrap();
    assert!(dispatch.server_legs.is_empty());
}

/// The `id` a `Doc` page's INIT ran with.
fn doc_init_id(payload: Value) -> serde_json::Value {
    let k = entity_kernel(serde_json::json!([{
        "name": "Main", "entity": entity_json("Note", &[]),
        "traits": [linked_trait("Reader", "Note", serde_json::json!([]))],
        "pages": [{ "name": "Doc", "path": "/docs/:id", "traits": [{ "ref": "Reader" }] }]
    }]));
    let outcomes = k.program_turn().dispatch_route_mount(Some("/docs/7"), &k.program_turn().route_mounts("/docs/7"), None, payload).unwrap();
    let init = outcomes.iter().find(|(t, r)| t == "Reader" && r.event.as_deref() == Some("INIT")).expect("Reader ran INIT");
    serde_json::to_value(init.1.payload.as_ref()).unwrap()["id"].clone()
}

// A browser's mount leg can carry a payload of its own (the `_awaitingInit` sidecar, a carried leg's) without the route
// params its client put on INIT; the host's route mount still hands each seed the params of the route it opens.
#[test]
fn a_route_mount_gives_its_seeds_the_route_params_its_leg_payload_lacks() {
    let leg_payload: Value = from_json_value(&serde_json::json!({ "_awaitingInit": [] })).unwrap();
    assert_eq!(doc_init_id(leg_payload), serde_json::json!("7"));
    assert_eq!(doc_init_id(Value::Null), serde_json::json!("7"), "no payload at all");
}

#[test]
fn control_a_param_the_leg_payload_carries_itself_wins() {
    let leg_payload: Value = from_json_value(&serde_json::json!({ "id": "from-leg" })).unwrap();
    assert_eq!(doc_init_id(leg_payload), serde_json::json!("from-leg"));
}

// A `$MOUNT` delivery names the trait it reaches (`listener`), so a listen can hear only its own page's mounts:
// `when (array/includes ?traits ?listener)` (owner 2026-12-07; every page's layout listened to every mount).
fn own_page_mount_kernel() -> Arc<RuntimeKernel> {
    let layout = |name: &str| serde_json::json!({
        "name": name, "linkedEntity": "Note",
        "listens": [{ "event": "$MOUNT", "triggers": "SEEN", "guard": ["array/includes", "@payload.traits", "@payload.listener"] }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SEEN" }] }
    });
    entity_kernel(serde_json::json!([{
        "name": "Main", "entity": entity_json("Note", &[]),
        "traits": [layout("HomeLayout"), layout("DocsLayout")],
        "pages": [
            { "name": "Home", "path": "/", "traits": [{ "ref": "HomeLayout" }] },
            { "name": "Docs", "path": "/docs", "traits": [{ "ref": "DocsLayout" }] }
        ]
    }]))
}

#[test]
fn each_mount_delivery_names_the_trait_it_reaches() {
    let k = nav_mount_kernel();
    assert_eq!(mount_payload(&k, "/docs", None)["listener"], "Trail");
}

#[test]
fn a_listen_guarded_on_its_own_name_hears_only_its_own_pages_mount() {
    let k = own_page_mount_kernel();
    let outcomes = k.program_turn().dispatch_route_mount(Some("/docs"), &k.program_turn().route_mounts("/docs"), None, Value::Null).unwrap();
    let heard: Vec<String> = ran(&outcomes).into_iter().filter(|r| r.ends_with(":SEEN")).collect();
    assert_eq!(heard, ["DocsLayout:SEEN"]);
}

#[test]
fn control_an_unguarded_mount_listener_still_hears_every_route() {
    let k = nav_mount_kernel();
    let outcomes = k.program_turn().dispatch_route_mount(Some("/"), &k.program_turn().route_mounts("/"), None, Value::Null).unwrap();
    assert!(ran(&outcomes).contains(&"Trail:SEEN".to_string()));
}

// A local listen (no source, no trigger) carries its own `when`: of two listeners of one emitted event, only the one whose
// guard holds steps (G-CROSS-774).
fn local_listen_kernel() -> Arc<RuntimeKernel> {
    let listener = |name: &str, id: &str| serde_json::json!({
        "name": name, "linkedEntity": "Note",
        "listens": [{ "event": "PLACE", "guard": ["=", "@payload.id", id], "source": { "kind": "any" } }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "PLACE" }]
        }
    });
    let sender = serde_json::json!({
        "name": "Layout", "linkedEntity": "Note",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PLACE", { "id": "b" }]] }]
        }
    });
    entity_kernel(serde_json::json!([{
        "name": "Main", "entity": entity_json("Note", &[]),
        "traits": [sender, listener("AtomA", "a"), listener("AtomB", "b")]
    }]))
}

#[test]
fn a_local_listen_whose_guard_holds_steps_and_the_other_listener_does_not() {
    let k = local_listen_kernel();
    let outcomes = k.program_turn().dispatch("Layout", None, "GO", Value::Null).unwrap();
    let heard: Vec<String> = ran(&outcomes).into_iter().filter(|r| r.ends_with(":PLACE")).collect();
    assert_eq!(heard, ["AtomB:PLACE"]);
}



/// `Host` (server, the only trait the page lists) draws the `[client]` `Child` under a `when` and emits `PING`, which
/// `Child` hears; `Child` draws on `SHOWN`, which its own arms emit. The browser runs `Child` (EXEC-ENDPOINT-3a).
fn client_child_kernel() -> Arc<RuntimeKernel> {
    let draw = serde_json::json!(["render-ui", "main", { "type": "stack", "children": [["when", true, "@trait.Child"]] }]);
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Host", "linkedEntity": "Note", "emits": [{ "event": "PING" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT", "effects": [draw.clone()] },
                      { "from": "idle", "to": "idle", "event": "SHOW", "effects": [draw, ["emit", "PING", {}]] }] } },
                { "name": "Child", "linkedEntity": "Note", "dispatch": "client",
                  "listens": [{ "event": "PING", "triggers": "PINGED", "source": { "kind": "trait", "trait": "Host" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "SHOWN", {}]] },
                      { "from": "idle", "to": "idle", "event": "PINGED", "effects": [["emit", "SHOWN", {}]] },
                      { "from": "idle", "to": "idle", "event": "SHOWN", "effects": [["render-ui", "main", { "type": "text", "content": "child" }]] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Host" }] }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

// G-CROSS-1142: a host never steps a browser-run child its server composer draws, so no server paint of the child can
// overwrite the browser's own.
#[test]
fn a_host_never_steps_a_client_child_its_server_composer_draws() {
    let k = client_child_kernel();
    let mounted = k.program_turn().dispatch_route_mount(Some("/"), &k.program_turn().route_mounts("/"), None, Value::Null).unwrap();
    assert!(ran(&mounted).iter().all(|r| !r.starts_with("Child:")), "the mount stepped Child on the host: {:?}", ran(&mounted));
    let shown = k.program_turn().dispatch("Host", None, "SHOW", Value::Null).unwrap();
    assert!(ran(&shown).iter().any(|r| r == "Host:SHOW"), "control: Host ran: {:?}", ran(&shown));
    assert!(ran(&shown).iter().all(|r| !r.starts_with("Child:")), "the host stepped Child: {:?}", ran(&shown));
}

fn embedding_schema(name: &str, entity: &str, host_protocol: Option<&str>) -> OrbitalSchema {
    let machine = |embed: serde_json::Value| serde_json::json!({ "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
            "effects": [["render-ui", "main", { "type": "stack", "children": [embed] }]] }] });
    let mut page = serde_json::json!({ "name": format!("{name}Page"), "path": if host_protocol.is_some() { "" } else { "/" },
        "traits": [{ "ref": format!("{name}Host") }] });
    if let Some(protocol) = host_protocol {
        page["protocol"] = serde_json::json!(protocol);
    }
    from_json_value(&serde_json::json!({
        "name": name,
        "typeContractVersion": 1, "orbitals": [{
            "name": name,
            "entity": { "name": entity, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": format!("{name}Host"), "stateMachine": machine(serde_json::json!(format!("@trait.{name}Child"))) },
                { "name": format!("{name}Child"), "stateMachine": machine(serde_json::json!("none")) }
            ],
            "pages": [page]
        }]
    }))
    .unwrap()
}

fn server() -> Arc<RuntimeKernel> {
    RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER))
}

#[test]
fn endpoint_mounted_holds_a_boot_pages_traits_and_the_ones_they_embed_and_not_a_route_pages() {
    let k = server();
    k.register_schema(embedding_schema("Boot", "BootRow", Some("boot"))).unwrap();
    k.register_schema(embedding_schema("Route", "RouteRow", None)).unwrap();
    assert!(k.endpoint_mounted("BootHost"));
    assert!(k.endpoint_mounted("BootChild"), "an embedded trait rides its listed host");
    assert!(!k.endpoint_mounted("RouteHost"));
    assert!(!k.endpoint_mounted("RouteChild"));
    assert!(!k.endpoint_mounted("Missing"));
}

#[test]
fn endpoint_mounted_reflects_a_part_registered_after_the_first() {
    let k = server();
    k.register_schema(embedding_schema("Route", "RouteRow", None)).unwrap();
    assert!(!k.endpoint_mounted("LateHost"));
    k.register_schema(embedding_schema("Late", "LateRow", Some("boot"))).unwrap();
    assert!(k.endpoint_mounted("LateHost") && k.endpoint_mounted("LateChild"));
    assert!(!k.endpoint_mounted("RouteHost"), "control: the earlier part is unchanged");
}
