//! EXEC-DATA conformance: what writing rows does to the trait that wrote them.


use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use serde_json::json;
use crate::support::TestKernel;

#[test]
fn exec_data_4_a_create_never_re_addresses_the_trait_that_ran_it() {
    let kernel = TestKernel::server().build(json!({
        "name": "Notes",
        "typeContractVersion": 1, "orbitals": [{
            "name": "NotesOrbital",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "scratch", "type": "string" }] },
            "traits": [{ "name": "Composer", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [
                        { "from": "on", "to": "on", "event": "DRAFT", "effects": [["set", "@entity.scratch", "kept"]] },
                        { "from": "on", "to": "on", "event": "SAVE", "effects": [["persist", "create", "Note", { "title": "created" }]] }
                    ] } }]
        }]
    }));
    kernel.program_turn().dispatch("Composer", None, "DRAFT", Value::Null).unwrap();
    let outcomes = kernel.program_turn().dispatch("Composer", None, "SAVE", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Composer" && r.executed), "control: the create ran");

    let frame = kernel.program_turn().snapshot_trait("Composer", None).entity;
    assert_eq!(frame.get_path("scratch"), Some(&Value::from("kept")), "the frame's scratch field survives the create");
    assert_ne!(frame.get_path("title"), Some(&Value::from("created")), "the created row is not adopted into the frame");
}

#[test]
fn exec_data_1_a_seeder_stamps_absent_or_blank_timestamps_and_keeps_authored_ones() {
    let instances: Vec<orbital_core_base::schema::sexpr::SObject> = from_json_value(&json!([
        { "title": "fresh" },
        { "title": "dated", "createdAt": "2020-01-01T00:00:00Z", "updatedAt": "" }
    ]))
    .unwrap();
    let now = "2026-10-26T00:00:00.000Z";
    let now_ms = 1_792_972_800_000.0;
    let fields: Vec<orbital_core_base::schema::FieldDefinition> =
        from_json_value(&json!([{ "name": "createdAt", "type": "string" }, { "name": "updatedAt", "type": "string" }])).unwrap();
    let rows = orbital_core_runtime::instance_rows("Note", &fields, &instances, now_ms);

    assert_eq!(rows[0].get_path("createdAt"), Some(&Value::from(now)), "absent is the seeding instant");
    assert_eq!(rows[0].get_path("updatedAt"), Some(&Value::from(now)));
    assert_eq!(rows[1].get_path("createdAt"), Some(&Value::from("2020-01-01T00:00:00Z")), "an authored value is kept");
    assert_eq!(rows[1].get_path("updatedAt"), Some(&Value::from(now)), "blank is the seeding instant");
}

#[test]
fn exec_data_1_a_seeder_stamp_follows_the_declared_field_type() {
    let field = |ty: &str| -> Vec<orbital_core_base::schema::FieldDefinition> {
        from_json_value(&json!([{ "name": "createdAt", "type": ty }, { "name": "updatedAt", "type": ty }])).unwrap()
    };
    let instances: Vec<orbital_core_base::schema::sexpr::SObject> =
        from_json_value(&json!([{ "title": "fresh" }, { "title": "kept", "createdAt": 5 }])).unwrap();
    let now_ms = 1_792_972_800_000.0;
    let stamp = |ty: &str| orbital_core_runtime::instance_rows("Note", &field(ty), &instances, now_ms);

    let numeric = stamp("number");
    assert_eq!(numeric[0].get_path("createdAt"), Some(&Value::from(now_ms)), "number is epoch ms");
    assert_eq!(numeric[0].get_path("updatedAt"), Some(&Value::from(now_ms)));
    assert_eq!(numeric[1].get_path("createdAt"), Some(&Value::from(5.0)), "an authored number is kept");
    assert_eq!(stamp("int")[0].get_path("createdAt"), Some(&Value::from(now_ms)), "int is epoch ms");
    assert_eq!(stamp("date")[0].get_path("createdAt"), Some(&Value::from("2026-10-26")), "date is the calendar day");
    for ty in ["instant", "datetime", "string"] {
        assert_eq!(
            stamp(ty)[0].get_path("createdAt"),
            Some(&Value::from("2026-10-26T00:00:00.000Z")),
            "{ty} is the ISO timestamp"
        );
    }
}

#[test]
fn exec_data_1_a_seeder_stamps_only_a_declared_timestamp_field() {
    let instances: Vec<orbital_core_base::schema::sexpr::SObject> =
        from_json_value(&json!([{ "title": "fresh" }, { "title": "kept", "createdAt": 5 }])).unwrap();
    let now_ms = 1_792_972_800_000.0;

    let rows = orbital_core_runtime::instance_rows("Note", &[], &instances, now_ms);
    assert_eq!(rows[0].get_path("createdAt"), None, "undeclared createdAt gets no stamp");
    assert_eq!(rows[0].get_path("updatedAt"), None, "undeclared updatedAt gets no stamp");
    assert_eq!(rows[1].get_path("createdAt"), Some(&Value::from(5.0)), "an authored value is kept even when undeclared");
    assert_eq!(rows[1].get_path("updatedAt"), None);

    let only_created: Vec<orbital_core_base::schema::FieldDefinition> =
        from_json_value(&json!([{ "name": "createdAt", "type": "number" }])).unwrap();
    let rows = orbital_core_runtime::instance_rows("Note", &only_created, &instances, now_ms);
    assert_eq!(rows[0].get_path("createdAt"), Some(&Value::from(now_ms)), "control: the declared field is stamped");
    assert_eq!(rows[0].get_path("updatedAt"), None, "control: the undeclared sibling is not");
}

fn carried_kernel(shared: bool) -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    use orbital_core_runtime::entity_source::EntitySource;
    let cache = std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new());
    let row = |v: serde_json::Value| -> Value { from_json_value(&v).unwrap() };
    cache.write("Note", "a", &row(json!({ "id": "a", "fromA": "A-field" }))).unwrap();
    cache.write("Note", "b", &row(json!({ "id": "b", "fromB": "B-field" }))).unwrap();
    TestKernel::server().source(cache).build(json!({
        "name": "Notes",
        "typeContractVersion": 1, "orbitals": [{
            "name": "NotesOrbital",
            "entity": { "name": "Note", "persistence": "persistent", "shared": shared,
                "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" },
                    { "name": "fromA", "type": "string" }, { "name": "fromB", "type": "string" },
                    { "name": "seenA", "type": "string", "nullable": true }, { "name": "seenB", "type": "string", "nullable": true }] },
            "traits": [{ "name": "Reader", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [{ "from": "on", "to": "on", "event": "READ", "effects": [
                        ["set", "@entity.seenA", "@entity.fromA"],
                        ["set", "@entity.seenB", "@entity.fromB"]] }] } }]
        }]
    }))
}

fn read_with_carried(kernel: &orbital_core_runtime::kernel::RuntimeKernel, carried: serde_json::Value) -> (Option<String>, Option<String>) {
    let mut by_trait = orbital_core_base::value::ValueMap::default();
    by_trait.insert("Reader".into(), from_json_value(&carried).unwrap());
    kernel.program_turn().seed_leg(&[], Some(&by_trait), Some("a"));
    let outcomes = kernel.program_turn().dispatch("Reader", Some("a"), "READ", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Reader" && r.executed), "the read ran");
    let frame = kernel.program_turn().snapshot_trait("Reader", Some("a")).entity;
    let seen = |field: &str| frame.get_path(field).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    (seen("seenA"), seen("seenB"))
}

/// EXEC-DATA-3: a carried row naming an `id` is that row, not the row at the dispatch's address.
#[test]
fn exec_data_3_a_carried_row_with_an_id_is_addressed_by_that_id() {
    let kernel = carried_kernel(false);
    let (seen_a, seen_b) = read_with_carried(&kernel, json!({ "id": "b", "title": "client" }));
    assert_eq!(seen_b.as_deref(), Some("B-field"), "id-carrying row: the stored row of its own id is read");
    assert_eq!(seen_a, None, "id-carrying row: the row at the dispatch address is not read");

    let control = carried_kernel(false);
    let (seen_a, seen_b) = read_with_carried(&control, json!({ "title": "client" }));
    assert_eq!(seen_a.as_deref(), Some("A-field"), "control, no id: the row at the dispatch address is read");
    assert_eq!(seen_b, None, "control, no id: another row is not read");
}

/// EXEC-DATA-3: an id-carrying row of a persisted shared entity is not folded; a non-shared one is.
#[test]
fn exec_data_3_an_id_carrying_row_of_a_persisted_shared_entity_is_not_folded() {
    let shared = carried_kernel(true);
    let (_, seen_b) = read_with_carried(&shared, json!({ "id": "b", "fromB": "client-B" }));
    assert_ne!(seen_b.as_deref(), Some("client-B"), "shared: the carried copy is not folded");

    let control = carried_kernel(false);
    let (_, seen_b) = read_with_carried(&control, json!({ "id": "b", "fromB": "client-B" }));
    assert_eq!(seen_b.as_deref(), Some("client-B"), "control, not shared: the carried copy folds");
}

fn server_read_fetch_errors(waivers: serde_json::Value, dispatch: Option<&str>) -> Vec<String> {
    server_read_fetch_errors_on(waivers, dispatch, serde_json::Value::Null)
}

fn server_read_fetch_errors_on(waivers: serde_json::Value, dispatch: Option<&str>, pages: serde_json::Value) -> Vec<String> {
    server_read_errors_on(serde_json::json!(["fetch", "Ticket", {}]), waivers, dispatch, pages)
}

fn server_read_errors_on(effect: serde_json::Value, waivers: serde_json::Value, dispatch: Option<&str>, pages: serde_json::Value) -> Vec<String> {
    let mut desk = serde_json::json!({ "name": "Desk", "linkedEntity": "Ticket",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "LOOK", "effects": [effect] }] } });
    if let Some(mode) = dispatch {
        desk["dispatch"] = serde_json::json!(mode);
    }
    let mut program = serde_json::json!({
        "name": "Desk",
        "typeContractVersion": 1, "orbitals": [{ "name": "Tickets",
            "entity": { "name": "Ticket", "persistence": "persistent", "collection": "tickets", "access_waivers": waivers,
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [desk] }]
    });
    if !pages.is_null() {
        program["orbitals"][0]["pages"] = pages;
    }
    let kernel = crate::support::TestKernel::server().build(program);
    let outcomes = kernel.program_turn().dispatch("Desk", None, "LOOK", orbital_core_base::value::Value::Null).unwrap();
    outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter(|e| e.is_failed())
        .filter_map(|e| e.error.clone())
        .collect()
}

#[test]
fn g_std_218_a_client_run_trait_cannot_fetch_an_entity_only_the_server_reads() {
    for mode in ["client", "optimistic"] {
        let errors = server_read_fetch_errors(serde_json::json!({ "read_server": "looked up before a viewer exists" }), Some(mode));
        assert!(errors.iter().any(|e| e.contains("declares `@read server`")), "{mode}: {errors:?}");
    }
}

/// EXEC-FIELD-3: `@read server` is the read gate's rule, so a door other than `fetch` applies it too.
#[test]
fn g_std_218_a_client_run_trait_cannot_persist_read_an_entity_only_the_server_reads() {
    let waiver = || serde_json::json!({ "read_server": "looked up before a viewer exists" });
    let read = || serde_json::json!(["persist", "read", "Ticket", "t1"]);
    for mode in ["client", "optimistic"] {
        let errors = server_read_errors_on(read(), waiver(), Some(mode), serde_json::Value::Null);
        assert!(errors.iter().any(|e| e.contains("declares `@read server`")), "{mode}: {errors:?}");
    }
    let server = server_read_errors_on(read(), waiver(), None, serde_json::Value::Null);
    assert!(server.iter().all(|e| !e.contains("@read server")), "control, the server program's own trait reads it: {server:?}");
    let open = server_read_errors_on(read(), serde_json::json!({ "read": "a public catalogue" }), Some("client"), serde_json::Value::Null);
    assert!(open.iter().all(|e| !e.contains("@read server")), "control, an open-read waiver refuses nobody: {open:?}");
}

#[test]
fn exec_fetch_4_an_optimistic_trait_of_the_servers_own_orbital_reads_a_server_read_entity() {
    let waiver = || serde_json::json!({ "read_server": "looked up before a viewer exists" });
    for protocol in ["boot", "http"] {
        let pages = serde_json::json!([{ "name": "Bg", "path": "", "protocol": protocol, "traits": [{ "ref": "Desk" }] }]);
        let errors = server_read_fetch_errors_on(waiver(), Some("optimistic"), pages);
        assert!(errors.iter().all(|e| !e.contains("@read server")), "{protocol}: no client program carries this trait: {errors:?}");
    }
    let routed = serde_json::json!([
        { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }] },
        { "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }
    ]);
    let errors = server_read_fetch_errors_on(waiver(), Some("optimistic"), routed);
    assert!(errors.iter().any(|e| e.contains("declares `@read server`")), "control, a route page ships the trait to the client: {errors:?}");
    let client = serde_json::json!([{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }] }]);
    let errors = server_read_fetch_errors_on(waiver(), Some("client"), client);
    assert!(errors.iter().any(|e| e.contains("declares `@read server`")), "control, a [client] trait never runs on the server: {errors:?}");
}

#[test]
fn g_std_218_control_a_server_trait_reads_it_and_an_open_waiver_stays_open_to_a_client_trait() {
    let server = server_read_fetch_errors(serde_json::json!({ "read_server": "looked up before a viewer exists" }), None);
    assert!(server.iter().all(|e| !e.contains("@read server")), "the server program's own trait reads it: {server:?}");
    let open = server_read_fetch_errors(serde_json::json!({ "read": "a public catalogue" }), Some("client"));
    assert!(open.iter().all(|e| !e.contains("@read server")), "an open-read waiver refuses nobody: {open:?}");
}

fn now_defaulted_kernel() -> (std::sync::Arc<orbital_core_runtime::entity_source::InMemoryEntityCache>, std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel>) {
    let cache = std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new());
    let kernel = TestKernel::server().source(cache.clone()).build(json!({
        "name": "Seen",
        "typeContractVersion": 1, "orbitals": [{
            "name": "SeenOrbital",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                "fields": [{ "name": "id", "type": "string" }, { "name": "at", "type": "datetime", "nullable": true },
                    { "name": "seenAt", "type": "datetime", "default": "@now" },
                    { "name": "createdAt", "type": "datetime", "default": "@now" },
                    { "name": "status", "type": "string", "default": "open" }] },
            "traits": [{ "name": "Writer", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [{ "from": "on", "to": "on", "event": "SAVE", "effects": [
                        ["persist", "create", "Note", { "id": "a", "at": "@now" }],
                        ["persist", "create", "Note", { "id": "b" }]] }] } }]
        }]
    }));
    (cache, kernel)
}

/// EXEC-DATA-5.
#[test]
fn exec_data_a_now_default_is_the_creating_steps_instant_for_any_field_name() {
    use orbital_core_runtime::entity_source::EntitySource;
    let (cache, kernel) = now_defaulted_kernel();
    let outcomes = kernel.program_turn().dispatch("Writer", None, "SAVE", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Writer" && r.executed), "control: the creates ran");
    let a = cache.read("Note", "a").expect("row a created");
    let b = cache.read("Note", "b").expect("row b created");
    let at = a.get_path("at").cloned().expect("the step's @now, written explicitly");
    assert!(at.as_str().is_some_and(|text| text != "@now" && text.contains('T')), "an instant, not the text: {at:?}");
    assert_eq!(a.get_path("seenAt"), Some(&at), "a non-stamp field's @now default is the step's instant");
    assert_eq!(b.get_path("seenAt"), Some(&at), "two rows created in one step share the instant");
    assert_eq!(a.get_path("createdAt"), Some(&at), "createdAt = @now still stores the step's instant");
    assert_eq!(a.get_path("status"), Some(&Value::from("open")), "control: a literal default is unchanged");
}

#[test]
fn exec_data_1_a_seeded_instance_takes_the_seeding_instant_for_a_now_default() {
    let instances: Vec<orbital_core_base::schema::sexpr::SObject> =
        from_json_value(&json!([{ "title": "fresh" }, { "title": "kept", "seenAt": "2020-01-01T00:00:00Z" }, { "title": "set", "status": "closed" }])).unwrap();
    let now_ms = 1_792_972_800_000.0;
    let fields: Vec<orbital_core_base::schema::FieldDefinition> = from_json_value(&json!([
        { "name": "seenAt", "type": "datetime", "default": "@now" },
        { "name": "day", "type": "date", "default": "@now" },
        { "name": "status", "type": "string", "default": "open" }
    ]))
    .unwrap();
    let rows = orbital_core_runtime::instance_rows("Note", &fields, &instances, now_ms);
    assert_eq!(rows[0].get_path("seenAt"), Some(&Value::from("2026-10-26T00:00:00.000Z")), "absent is the seeding instant");
    assert_eq!(rows[0].get_path("day"), Some(&Value::from("2026-10-26")), "in the shape the field's type holds it");
    assert_eq!(rows[1].get_path("seenAt"), Some(&Value::from("2020-01-01T00:00:00Z")), "an authored value is kept");
    assert_eq!(rows[0].get_path("status"), Some(&Value::from("open")), "a literal default is the seeder's to apply, as a create applies it");
    assert_eq!(rows[2].get_path("status"), Some(&Value::from("closed")), "control: an authored value is kept");
}

fn seeded_note_kernel() -> orbital_core_runtime::embed::EmbeddedKernel {
    let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&json!({
        "name": "Notes",
        "typeContractVersion": 1, "orbitals": [{
            "name": "NotesOrbital",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" },
                    { "name": "createdAt", "type": "datetime" },
                    { "name": "status", "type": "string", "default": "open" }] },
            "traits": [{ "name": "Reader", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] } }]
        }]
    }))
    .unwrap();
    orbital_core_runtime::embed::EmbeddedKernel::new(schema, "c1").unwrap()
}

/// EXEC-DATA-1: a host seed makes its rows as a create makes them.
#[test]
fn exec_data_1_a_host_seed_stamps_the_row_and_applies_its_literal_defaults() {
    use orbital_core_runtime::entity_source::EntitySource;
    let kernel = seeded_note_kernel();
    let row = |v: serde_json::Value| -> Value { from_json_value(&v).unwrap() };
    kernel
        .seed("Note", vec![row(json!({ "id": "a", "title": "fresh" })), row(json!({ "id": "b", "title": "set", "createdAt": "2020-01-01T00:00:00Z", "status": "closed" }))])
        .unwrap();
    let stored = |id: &str| kernel.entities().read("Note", id).expect("seeded");
    let stamp = stored("a").get_path("createdAt").and_then(Value::as_str).map(str::to_string).expect("a declared createdAt is stamped");
    assert!(stamp.starts_with("20") && stamp.ends_with('Z') && stamp.contains('T'), "the kernel clock's instant as ISO text: {stamp}");
    assert_eq!(stored("a").get_path("status"), Some(&Value::from("open")), "the literal default");
    assert_eq!(stored("b").get_path("createdAt"), Some(&Value::from("2020-01-01T00:00:00Z")), "control: an authored stamp is kept");
    assert_eq!(stored("b").get_path("status"), Some(&Value::from("closed")), "control: an authored value is kept");
}

fn pulse_kernel(persistence: &str, clock: std::sync::Arc<std::sync::atomic::AtomicU64>) -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    let mut entity = json!({ "name": "Pulse", "persistence": persistence,
        "fields": [{ "name": "id", "type": "string" },
            { "name": "seenAt", "type": "instant", "default": "@now" },
            { "name": "tick", "type": "number", "default": "@now" },
            { "name": "status", "type": "string", "default": "open" },
            { "name": "copy", "type": "instant", "nullable": true },
            { "name": "n", "type": "number", "nullable": true }] });
    if persistence != "runtime" {
        entity["collection"] = json!("pulses");
    }
    if persistence == "persistent" {
        entity["access_waivers"] = json!({ "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" });
    }
    TestKernel::server()
        .config(orbital_core_runtime::config::KernelConfig {
            clock: Some(std::sync::Arc::new(move || clock.load(std::sync::atomic::Ordering::SeqCst) as f64)),
            ..orbital_core_runtime::config::KernelConfig::default()
        })
        .build(json!({
            "name": "Pulses",
            "typeContractVersion": 1, "orbitals": [{
                "name": "PulseOrbital",
                "entity": entity,
                "traits": [{ "name": "Watcher", "linkedEntity": "Pulse",
                    "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                        "transitions": [
                            { "from": "on", "to": "on", "event": "LOOK", "guard": ["==", "@entity.status", "open"], "effects": [] },
                            { "from": "on", "to": "on", "event": "BUMP", "effects": [
                                ["set", "@entity.n", 1],
                                ["set", "@entity.copy", "@entity.seenAt"]] }
                        ] } }]
            }]
        }))
}

fn pulse_step(kernel: &orbital_core_runtime::kernel::RuntimeKernel, id: &str, event: &str) -> Value {
    let outcomes = kernel.program_turn().dispatch("Watcher", Some(id), event, Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Watcher" && r.executed), "{event} on {id} ran");
    kernel.program_turn().snapshot_trait("Watcher", Some(id)).entity
}

/// Owner ruling 2026-12-01: a `[runtime]` instance's `@now` default is resolved once, on the step that first shows it.
#[test]
fn exec_data_a_runtime_instances_now_default_is_the_instant_of_the_step_that_first_shows_it() {
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1_792_972_800_000));
    let kernel = pulse_kernel("runtime", clock.clone());
    let first = "2026-10-26T00:00:00.000Z";

    let a = pulse_step(&kernel, "a", "LOOK");
    assert_eq!(a.get_path("seenAt"), Some(&Value::from(first)), "a read before any write holds the step's instant");
    assert_eq!(a.get_path("tick"), Some(&Value::from(1_792_972_800_000.0)), "in the shape the field's type holds it");

    clock.store(1_792_972_801_000, std::sync::atomic::Ordering::SeqCst);
    let a = pulse_step(&kernel, "a", "BUMP");
    assert_eq!(a.get_path("seenAt"), Some(&Value::from(first)), "the first write keeps the instant the read showed");
    assert_eq!(a.get_path("copy"), Some(&Value::from(first)), "the step reads the instant it keeps");
    assert_eq!(a.get_path("n"), Some(&Value::from(1)), "control: the write landed");

    clock.store(1_792_972_802_000, std::sync::atomic::Ordering::SeqCst);
    let b = pulse_step(&kernel, "b", "BUMP");
    assert_eq!(b.get_path("seenAt"), Some(&Value::from("2026-10-26T00:00:02.000Z")), "another instance holds its own dispatch's instant");
    assert_eq!(b.get_path("copy"), b.get_path("seenAt"), "a write before any read stores what the step read");

    clock.store(1_792_972_803_000, std::sync::atomic::Ordering::SeqCst);
    let a = pulse_step(&kernel, "a", "LOOK");
    assert_eq!(a.get_path("seenAt"), Some(&Value::from(first)), "a later read shows the same instant");
    assert_eq!(a.get_path("status"), None, "control: a literal default stays a default, never stamped into the frame");
}

/// The pre-create view of a persisted entity shows no `@now` default: the row takes the creating step's instant.
#[test]
fn exec_data_control_a_persisted_entitys_view_before_a_row_holds_no_now_default() {
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1_792_972_800_000));
    let kernel = pulse_kernel("persistent", clock);
    let a = pulse_step(&kernel, "a", "BUMP");
    assert_eq!(a.get_path("seenAt"), None, "no instant is invented before the create");
    assert!(a.get_path("copy").is_none_or(Value::is_null), "the step read no instant: {a:?}");
    assert_eq!(a.get_path("n"), Some(&Value::from(1)), "control: the write landed");
}

fn now_default_program(shared: bool) -> serde_json::Value {
    json!({
        "name": "Stamps",
        "typeContractVersion": 1, "orbitals": [{
            "name": "StampsOrbital",
            "entity": { "name": "Slot", "persistence": "runtime", "shared": shared,
                "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "copy", "type": "string" },
                    { "name": "timestamp", "type": "string", "default": "@now", "intrinsic": true }
                ] },
            "traits": [{ "name": "Reader", "linkedEntity": "Slot",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [{ "from": "on", "to": "on", "event": "READ", "effects": [["set", "@entity.copy", "@entity.timestamp"]] }] } }]
        }]
    })
}

/// G-ORBITAL-CORE-274: an `@intrinsic` `@now` default of a shared runtime entity resolves on the first step.
#[test]
fn a_now_default_on_an_intrinsic_field_of_a_shared_runtime_entity_resolves_on_the_first_step() {
    let kernel = TestKernel::server().build(now_default_program(true));
    kernel.program_turn().dispatch("Reader", None, "READ", Value::Null).unwrap();
    let frame = kernel.program_turn().snapshot_trait("Reader", None).entity;
    let copy = frame.get_path("copy").cloned().unwrap_or(Value::Null);
    assert!(matches!(&copy, Value::String(text) if !text.is_empty() && text.as_str() != "@now"), "the default is an instant, not the unresolved `@now`: {copy:?}");
}
