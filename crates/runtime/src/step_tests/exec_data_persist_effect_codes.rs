// `ServerEffectResult.code` on a persist update/delete: `no-row-key` when no row key resolves,
// `not-found` when the keyed row is absent, none when it lands. One fixture, read by this suite and by
// `@almadar/runtime` `persist-effect-codes.test.ts` (canonical source orbital-core
// `fixtures/effect-codes`, mirrored into `tests/baked/`).
use orbital_core_base::json_value::{from_json_str, from_json_value};
use {orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache}, orbital_core_runtime::kernel::RuntimeKernel};
use {orbital_core_runtime::effects::response::EventResponse, orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use orbital_core_runtime::resumable::{BlockingHost, IoRequest};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
struct Expect {
    success: bool,
    code: Option<String>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    event: String,
    payload: serde_json::Value,
    expect: Expect,
}

#[derive(Deserialize)]
struct Vector {
    schema: OrbitalSchema,
    cases: Vec<Case>,
}

fn vector() -> Vector {
    let path = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .join("tests/baked/effect-codes/persist-codes.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} unreadable: {e}", path.display()));
    from_json_str(&raw).unwrap_or_else(|e| panic!("persist-codes.json malformed: {e}"))
}

fn run(vector: &Vector, case: &Case) -> EventResponse {
    let store = InMemoryEntityCache::new();
    let schema = serde_json::to_value(&vector.schema).unwrap();
    for orbital in schema["orbitals"].as_array().into_iter().flatten() {
        let entity = &orbital["entity"];
        for row in entity["instances"].as_array().into_iter().flatten() {
            store.create(entity["name"].as_str().unwrap(), &from_json_value(row).unwrap()).unwrap();
        }
    }
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(store) as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(vector.schema.clone()).unwrap();
    let payload: Value = from_json_value(&case.payload).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Editor", None, &case.event, payload)
        .unwrap();
    EventResponse::from_process_results(&outcomes, "Editor", &case.event)
}

#[test]
fn every_case_reports_the_fixtures_success_and_code() {
    let vector = vector();
    assert!(vector.cases.len() >= 6);
    for case in &vector.cases {
        let response = run(&vector, case);
        let persist = response
            .effect_results
            .iter()
            .flatten()
            .find(|r| serde_json::to_value(r).unwrap()["effect"] == "persist")
            .unwrap_or_else(|| {
                panic!(
                    "{}: no persist result in {:?}",
                    case.name, response.effect_results
                )
            });
        let wire = serde_json::to_value(persist).unwrap();
        assert_eq!(
            wire["success"], case.expect.success,
            "{}: {wire}",
            case.name
        );
        assert_eq!(
            wire.get("code").and_then(serde_json::Value::as_str),
            case.expect.code.as_deref(),
            "{}: {wire}",
            case.name
        );
    }
}

// EXEC-STORE-4: a store-bound entity's persist/fetch is answered by its driver orbital in-kernel.
fn store_program(bound: bool) -> OrbitalSchema {
    store_program_seeded(bound, false)
}

fn store_program_seeded(bound: bool, seeded: bool) -> OrbitalSchema {
    store_program_querying(bound, seeded, None)
}

/// `query`: the driver's declared `queryCapabilities` and whether it answers ROWS_QUERY (`true`) or declines it.
fn store_program_querying(bound: bool, seeded: bool, query: Option<bool>) -> OrbitalSchema {
    from_json_value(&store_program_json(bound, seeded, query)).unwrap()
}

fn mirror_batch_field() -> serde_json::Value {
    let text = || serde_json::json!({ "type": "string" });
    let record = |properties: serde_json::Value| serde_json::json!({ "type": "object", "properties": properties });
    let op = record(serde_json::json!({
        "kind": text(), "entityType": text(), "id": text(),
        "data": record(serde_json::json!({ "id": text(), "used": { "type": "boolean" }, "status": text(), "owner": text(), "createdAt": text(), "updatedAt": text() })),
        "guard": record(serde_json::json!({ "kind": text(), "field": text(), "op": text(), "value": { "type": "boolean" } })),
    }));
    let index = record(serde_json::json!({ "fields": { "type": "array", "items": text() }, "orderBy": text() }));
    let column = record(serde_json::json!({ "name": text(), "type": text(), "many": { "type": "boolean" } }));
    serde_json::json!({ "name": "batch", "type": "object", "properties": {
        "ops": { "type": "array", "items": op },
        "entityType": text(),
        "indexes": { "type": "array", "items": index },
        "fields": { "type": "array", "items": column, "nullable": true },
    } })
}

fn store_program_json(bound: bool, seeded: bool, query: Option<bool>) -> serde_json::Value {
    let mut ticket = serde_json::json!({ "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
        "fields": [{ "name": "id", "type": "string" }, { "name": "used", "type": "boolean" }] });
    if bound {
        ticket["store"] = serde_json::json!("Rows");
    }
    if seeded {
        ticket["instances"] = serde_json::json!([{ "id": "t1", "used": false }]);
    }
    let emit = |event: &str, body: serde_json::Value| serde_json::json!([["emit", event, body]]);
    let first_op_id = serde_json::json!(["object/get", ["array/nth", "@payload.batch.ops", 0], "id"]);
    let mirror_then = |event: &str, body: serde_json::Value| {
        serde_json::json!([["persist", "create", "Mirror", { "id": "@payload.key", "batch": "@payload.batch" }], ["emit", event, body]])
    };
    let mut program = serde_json::json!({ "name": "store-seam", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets", "pages": [], "entity": ticket, "traits": [{ "name": "Desk", "linkedEntity": "Ticket",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "TAKE", "name": "TAKE" }, { "key": "TAKE_UNUSED", "name": "TAKE_UNUSED" }, { "key": "LOOK", "name": "LOOK" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "TAKE", "effects": [["persist", "delete", "Ticket", "@payload.id"]] },
                    { "from": "idle", "to": "idle", "event": "TAKE_UNUSED", "effects": [["persist", "delete", "Ticket", "@payload.id",
                        { "where": ["fn", "row", ["=", "@row.used", false]] }]] },
                    { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket",
                        { "id": "@payload.id", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] }
                ] } }] },
        { "name": "Rows", "pages": [], "entity": { "name": "Mirror", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
            "fields": [{ "name": "id", "type": "string" }, mirror_batch_field()] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "ROWS_QUERY", "name": "ROWS_QUERY" }, { "key": "ROWS_WRITE", "name": "ROWS_WRITE" }],
                "transitions": [
                    { "from": "ready", "to": "ready", "event": "ROW_READ", "guard": ["=", "@payload.id", "t1"],
                      "effects": emit("ROW_FOUND", serde_json::json!({ "key": "@payload.key", "row": { "id": "t1", "used": false } })) },
                    { "from": "ready", "to": "ready", "event": "ROW_READ", "guard": ["!=", "@payload.id", "t1"],
                      "effects": emit("ROW_FOUND", serde_json::json!({ "key": "@payload.key" })) },
                    { "from": "ready", "to": "ready", "event": "ROW_LIST",
                      "effects": emit("ROWS_LISTED", serde_json::json!({ "key": "@payload.key", "rows": [{ "id": "t1", "used": false }] })) },
                    { "from": "ready", "to": "ready", "event": "ROWS_QUERY", "effects": match query {
                        Some(false) => emit("STORE_UNSUPPORTED", serde_json::json!({ "key": "@payload.key", "reason": "no index" })),
                        _ => emit("ROWS_PAGE", serde_json::json!({ "key": "@payload.key", "rows": [{ "id": "t1", "used": true }], "total": 1 })),
                    } },
                    { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "guard": ["=", first_op_id.clone(), "t1"],
                      "effects": mirror_then("ROWS_WRITTEN", serde_json::json!({ "key": "@payload.key", "outcomes": [{ "kind": "deleted", "before": { "id": "t1", "used": false } }] })) },
                    { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "guard": ["!=", first_op_id, "t1"],
                      "effects": mirror_then("ROWS_WRITTEN", serde_json::json!({ "key": "@payload.key", "outcomes": [{ "kind": "not-found" }] })) }
                ] } }] }
    ] });
    if query.is_some() {
        let full = serde_json::to_value(orbital_core_runtime::row_query::QueryCapabilities::full()).unwrap();
        program["orbitals"][1]["config"] = serde_json::json!({ "queryCapabilities": { "type": "QueryCapabilities", "default": full } });
    }
    program
}

fn store_run(bound: bool, event: &str, id: &str) -> Vec<serde_json::Value> {
    store_run_program(store_program(bound), bound, event, id).0
}

fn store_run_program(program: OrbitalSchema, bound: bool, event: &str, id: &str) -> (Vec<serde_json::Value>, Vec<IoRequest>) {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(program).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, asked) = (Arc::clone(&host_rows), Arc::clone(&asked));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            let ticket = matches!(request, IoRequest::ReadRow { entity_type, .. } | IoRequest::DeleteRow { entity_type, .. } if entity_type == "Ticket");
            assert!(!(bound && ticket), "a store-bound row ask reached the host: {request:?}");
            asked.lock().unwrap().push(request.clone());
            BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request)
        })
    });
    let payload: Value = from_json_value(&(serde_json::json!({ "id": id }))).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, event, payload).unwrap_or_else(|e| panic!("{event} {id}: {e:?}"));
    let results = EventResponse::from_process_results(&outcomes, "Desk", event)
        .effect_results
        .iter()
        .flatten()
        .map(|r| serde_json::to_value(r).unwrap())
        .collect();
    let asked = asked.lock().unwrap().clone();
    (results, asked)
}

fn mirrored_batches(asked: &[IoRequest]) -> Vec<serde_json::Value> {
    asked
        .iter()
        .filter_map(|r| match r {
            IoRequest::CreateRow { entity_type, data, .. } if entity_type == "Mirror" => {
                Some(orbital_core_base::json_value::value_to_json(data)["batch"].clone())
            }
            _ => None,
        })
        .collect()
}

// P-074: the kernel seeds no declared `instances`; a program seeds by composing std-seed-instances.
#[test]
fn a_bound_entitys_declared_instances_are_not_seeded_by_the_kernel() {
    let (_, asked) = store_run_program(store_program_seeded(true, true), true, "LOOK", "t1");
    let creates: Vec<_> = mirrored_batches(&asked).iter().flat_map(|b| b["ops"].as_array().cloned().unwrap_or_default()).filter(|op| op["kind"] == "create").collect();
    assert!(creates.is_empty(), "{asked:?}");
    let (_, unseeded) = store_run_program(store_program_seeded(true, false), true, "LOOK", "t1");
    assert!(mirrored_batches(&unseeded).is_empty(), "control: no instances, no batch: {unseeded:?}");
}

// The seed batch is a barrier: a dispatch writes each unlanded seed before its first step (EXEC-STORE-4). A raw host start
// holds its process until it ends and a second is refused busy (EXEC-CONC-1), so no dispatch steps while another's seed is
// still being written; the next one finds it landed and writes it no more.
#[test]
fn a_dispatch_writes_the_seed_before_its_first_step_and_a_later_one_finds_it_landed() {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(store_program_seeded(true, true)).unwrap();
    let payload = || -> Value { from_json_value(&(serde_json::json!({ "id": "t1" }))).unwrap() };
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, asked) = (Arc::clone(&host_rows), Arc::clone(&asked));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            asked.lock().unwrap().push(request.clone());
            BlockingHost { source: host_rows.as_ref(), service: None, substrate: None }.answer(request)
        })
    });
    let run = || {
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, "LOOK", payload()).unwrap();
        (outcomes, std::mem::take(&mut *asked.lock().unwrap()))
    };
    let seen = |outcomes: &orbital_core_runtime::resumable::DispatchOutcomes| {
        EventResponse::from_process_results(outcomes, "Desk", "LOOK")
            .effect_results
            .iter()
            .flatten()
            .any(|r| serde_json::to_value(r).unwrap()["target"] == "SEEN")
    };
    let (outcomes, _) = run();
    assert!(seen(&outcomes), "the first dispatch's step read the seeded row");
    let (outcomes, asked) = run();
    assert!(seen(&outcomes));
    assert!(mirrored_batches(&asked).is_empty(), "a landed seed is written once: {asked:?}");
}

// resolve-rows on a bound entity reads the page its driver answers, the same as a fetch.
fn resolve_t1(bound: bool) -> Result<orbital_core_runtime::row_query::RowPage, String> {
    resolve_t1_in(store_program(bound), bound)
}

fn resolve_t1_in(program: OrbitalSchema, bound: bool) -> Result<orbital_core_runtime::row_query::RowPage, String> {
    use orbital_core_runtime::resumable::{IoReply, ResolveProgress};
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(program).unwrap();
    let reference = from_json_value(&(serde_json::json!({ "entityType": "Ticket", "ids": ["t1"], "total": 1, "query": {} }))).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let _sink = crate::support::hosted(&kernel, {
        let host_rows = Arc::clone(&host_rows);
        crate::support::answers(move |_: &_, request: &IoRequest| BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request))
    });
    let mut progress = kernel.program_turn().start_resolve_rows(&reference, None).map_err(|e| e.to_string())?;
    loop {
        match progress {
            ResolveProgress::Done(page) => return Ok(page),
            ResolveProgress::Await { continuation, requests } => {
                if requests.is_empty() {
                    let (landed, wait) = std::sync::mpsc::channel();
                    continuation.when_reply_ready(Box::new(move || { let _ = landed.send(()); }));
                    wait.recv().map_err(|e| e.to_string())?;
                }
                let replies = requests
                    .iter()
                    .map(|p| {
                        let ticket = matches!(&p.request, IoRequest::QueryRows { entity_type, .. } if entity_type == "Ticket");
                        assert!(!(bound && ticket), "a store-bound row ask reached the host: {p:?}");
                        IoReply { id: p.id, answer: BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(&p.request) }
                    })
                    .collect();
                progress = kernel.program_turn().resume_resolve_rows(continuation, replies).map_err(|e| e.to_string())?;
            }
        }
    }
}

#[test]
fn a_bound_entitys_resolve_rows_reads_the_page_its_driver_answers() {
    let page = resolve_t1(true).unwrap();
    assert_eq!((page.rows.len(), page.total), (1, 1), "{page:?}");
    let control = resolve_t1(false).unwrap();
    assert!(control.rows.is_empty(), "{control:?}");
}

// A driver declaring queryCapabilities gets the query (ROWS_QUERY); STORE_UNSUPPORTED or none falls back to ROW_LIST.
#[test]
fn a_bound_resolve_pushes_its_query_to_a_driver_that_declares_capabilities() {
    let used = |query: Option<bool>| {
        let page = resolve_t1_in(store_program_querying(true, false, query), true).unwrap();
        assert_eq!(page.rows.len(), 1, "{page:?}");
        serde_json::to_value(&page.rows[0]).unwrap()["used"].clone()
    };
    assert_eq!(used(Some(true)), true, "pushed down: the driver's ROWS_PAGE row");
    assert_eq!(used(Some(false)), false, "declined: the listed row");
    assert_eq!(used(None), false, "control: no capabilities, the listed row");
}

fn persist_wire(results: &[serde_json::Value]) -> &serde_json::Value {
    results.iter().find(|r| r["effect"] == "persist").unwrap_or_else(|| panic!("no persist result in {results:?}"))
}

#[test]
fn a_bound_entitys_persist_delete_is_answered_by_its_driver_orbital() {
    let taken = store_run(true, "TAKE", "t1");
    assert_eq!(persist_wire(&taken)["success"], true, "{taken:?}");
    let gone = store_run(true, "TAKE", "nope");
    assert_eq!(persist_wire(&gone)["success"], false, "{gone:?}");
}

#[test]
fn control_an_unbound_entity_reads_the_kernel_store_where_the_row_is_absent() {
    let results = store_run(false, "TAKE", "t1");
    assert_eq!(persist_wire(&results)["success"], false, "{results:?}");
}

#[test]
fn a_bound_entitys_fetch_reads_the_row_its_driver_answers() {
    let seen = store_run(true, "LOOK", "t1");
    assert!(seen.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "{seen:?}");
    let fetched = seen.iter().find(|r| r["effect"] == "fetch").unwrap();
    assert_eq!(fetched["data"], serde_json::json!([{ "id": "t1", "used": false }]), "{seen:?}");
    let control = store_run(false, "LOOK", "t1");
    assert!(!control.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "{control:?}");
}

// G-ORBITAL-CORE-160: a row a store driver answers that does not fit its declaration fails the fetch on its failure route.
#[test]
fn a_misfit_row_from_a_store_driver_answers_the_fetchs_failure_event() {
    let mut program = store_program_json(true, false, None);
    let read = &mut program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"][0]["effects"][0][2]["row"];
    assert_eq!(read["used"], serde_json::json!(false), "the driver's ROW_READ answer");
    read["used"] = serde_json::json!("yes");
    let seen = store_run_program(from_json_value(&program).unwrap(), true, "LOOK", "t1").0;
    assert!(seen.iter().any(|r| r["effect"] == "emit" && r["target"] == "UNSEEN"), "the failure route fires: {seen:?}");
    assert!(!seen.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "{seen:?}");
    let control = store_run(true, "LOOK", "t1");
    assert!(control.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "control: a fitting row succeeds: {control:?}");

    let listing = |used: serde_json::Value| {
        let mut program = store_program_json(true, false, None);
        let desk = &mut program["orbitals"][0]["traits"][0]["stateMachine"];
        desk["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "LIST", "name": "LIST" }));
        desk["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "LIST",
            "effects": [["fetch", "Ticket", { "limit": 10, "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] }));
        program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"][2]["effects"][0][2]["rows"][0]["used"] = used;
        store_run_program(from_json_value(&program).unwrap(), true, "LIST", "t1").0
    };
    let listed = listing(serde_json::json!(7));
    assert!(listed.iter().any(|r| r["effect"] == "emit" && r["target"] == "UNSEEN"), "a listed misfit row fails the fetch: {listed:?}");
    let fits = listing(serde_json::json!(false));
    assert!(fits.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "control: {fits:?}");
}

// EXEC-DIST-9 + EXEC-STORE-4: a driver mounted only on a `boot` page answers a viewer session's ask in the ask's
// frame, including the deliveries it makes to itself before it replies (a store driver's send, G-CROSS-564).
fn two_step_driver_program(boot: bool) -> OrbitalSchema {
    let mut program = store_program_json(true, false, None);
    let driver = &mut program["orbitals"][1]["traits"][0]["stateMachine"];
    driver["states"].as_array_mut().unwrap().push(serde_json::json!({ "name": "busy" }));
    driver["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "RD_NEXT", "name": "RD_NEXT" }));
    let transitions = driver["transitions"].as_array_mut().unwrap();
    transitions.retain(|t| t["event"] != "ROW_READ");
    transitions.push(serde_json::json!({ "from": "ready", "to": "busy", "event": "ROW_READ",
        "effects": [["emit", "RD_NEXT", { "key": "@payload.key", "id": "@payload.id" }]] }));
    transitions.push(serde_json::json!({ "from": "busy", "to": "ready", "event": "RD_NEXT",
        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "@payload.id", "used": false } }]] }));
    program["orbitals"][0]["pages"] = serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }]);
    if boot {
        program["orbitals"][1]["pages"] = serde_json::json!([{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }]);
    }
    from_json_value(&program).unwrap()
}

fn look_in_session(boot: bool) -> Vec<serde_json::Value> {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(two_step_driver_program(boot)).unwrap();
    assert_eq!(kernel.program_wide("RowsDriver"), boot);
    let host_rows = InMemoryEntityCache::new();
    let _sink = crate::support::hosted(&kernel, {
        crate::support::answers(move |_: &_, request: &IoRequest| BlockingHost { source: &host_rows, service: None, substrate: None }.answer(request))
    });
    let payload: Value = from_json_value(&(serde_json::json!({ "id": "t1" }))).unwrap();
    let outcomes = crate::support::door::run(&kernel.host_turn(Some("tab-a")), "Desk", None, "LOOK", payload).unwrap();
    EventResponse::from_process_results(&outcomes, "Desk", "LOOK")
        .effect_results
        .iter()
        .flatten()
        .map(|r| serde_json::to_value(r).unwrap())
        .collect()
}

#[test]
fn a_boot_mounted_driver_answers_a_viewer_sessions_ask_after_a_delivery_to_itself() {
    let seen = look_in_session(true);
    assert!(seen.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "{seen:?}");
    let fetched = seen.iter().find(|r| r["effect"] == "fetch").unwrap();
    assert_eq!(fetched["data"], serde_json::json!([{ "id": "t1", "used": false }]), "{seen:?}");
}

#[test]
fn control_a_route_less_driver_answers_the_same_ask_after_a_delivery_to_itself() {
    let seen = look_in_session(false);
    assert!(seen.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "{seen:?}");
}

// G-CROSS-852 + EXEC-STORE-4: once the kernel has read a driver's answer, the ask's frame is gone, so a driver that
// leaves its fields set (store drivers, std-http-client and std-timeout did) does not leave an instance per ask behind.
fn stateful_driver_program(resets: bool) -> OrbitalSchema {
    let done = if resets { serde_json::json!([["set", "@entity.phase", ""]]) } else { serde_json::json!([]) };
    let mut found = done.as_array().unwrap().clone();
    found.push(serde_json::json!(["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "@payload.id", "used": false } }]));
    let mut program = store_program_json(true, false, None);
    program["orbitals"][1]["entity"] = serde_json::json!({ "name": "Flight", "persistence": "runtime",
        "fields": [{ "name": "id", "type": "string" }, { "name": "phase", "type": "string", "default": "" }] });
    program["orbitals"][1]["traits"] = serde_json::json!([
        { "name": "RowsDriver", "linkedEntity": "Flight",
          "emits": [{ "event": "HELP", "scope": "internal", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "id", "type": "string" }] }],
          "listens": [{ "event": "HELPED", "triggers": "RD_NEXT", "source": { "kind": "trait", "trait": "RowsHelper" } }],
          "stateMachine": { "states": [{ "name": "ready", "isInitial": true }, { "name": "busy" }],
            "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "RD_NEXT", "name": "RD_NEXT" }],
            "transitions": [
                { "from": "ready", "to": "busy", "event": "ROW_READ",
                  "effects": [["set", "@entity.phase", "read"], ["emit", "HELP", { "key": "@payload.key", "id": "@payload.id" }]] },
                { "from": "busy", "to": "ready", "event": "RD_NEXT", "effects": found }] } },
        { "name": "RowsHelper", "linkedEntity": "Flight",
          "emits": [{ "event": "HELPED", "scope": "internal", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "id", "type": "string" }] }],
          "listens": [{ "event": "HELP", "triggers": "HELP", "source": { "kind": "trait", "trait": "RowsDriver" } }],
          "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "HELP", "name": "HELP" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "HELP",
                "effects": [["set", "@entity.phase", if resets { "" } else { "helped" }], ["emit", "HELPED", { "key": "@payload.key", "id": "@payload.id" }]] }] } }
    ]);
    program["orbitals"][0]["pages"] = serde_json::json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }]);
    from_json_value(&program).unwrap()
}

fn table(kernel: &RuntimeKernel, name: &str) -> f64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap()
}

/// The kernel's live instance count after each of `looks` fetches through the driver, and what each fetch saw.
fn instances_after_looks(program: OrbitalSchema, looks: usize) -> (Vec<usize>, Vec<bool>) {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(program).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let _sink = crate::support::hosted(&kernel, {
        let host_rows = Arc::clone(&host_rows);
        crate::support::answers(move |_: &_, request: &IoRequest| BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request))
    });
    let mut counts = Vec::new();
    let mut seen = Vec::new();
    for _ in 0..looks {
        let payload: Value = from_json_value(&serde_json::json!({ "id": "t1" })).unwrap();
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, "LOOK", payload).unwrap();
        let results = EventResponse::from_process_results(&outcomes, "Desk", "LOOK").effect_results;
        seen.push(results.iter().flatten().map(|r| serde_json::to_value(r).unwrap()).any(|r| r["effect"] == "emit" && r["target"] == "SEEN"));
        // The frame of an answered ask ends in its own turn, after the answer: it closes (`storeAskFrames`), then drops
        // its instances, and until then it counts as retired.
        crate::support::until("the answered asks' frames end", || table(&kernel, "storeAskFrames") == 0.0 && table(&kernel, "retiredStoreAsks") == 0.0);
        counts.push(kernel.stats().active_instances);
    }
    (counts, seen)
}

#[test]
fn an_answered_store_ask_leaves_no_instance_of_its_driver_or_its_helper_behind() {
    let (counts, seen) = instances_after_looks(stateful_driver_program(false), 3);
    assert_eq!(seen, vec![true, true, true], "every fetch read its row");
    assert_eq!(counts[0], counts[2], "three fetches hold what one does: {counts:?}");
}

#[test]
fn edge_a_driver_that_resets_its_fields_leaves_none_either() {
    let (counts, seen) = instances_after_looks(stateful_driver_program(true), 3);
    assert_eq!(seen, vec![true, true, true]);
    assert_eq!(counts[0], counts[2], "{counts:?}");
}

// std-http-client closes its socket after it has replied: that helper's instance stays until the close lands.
#[test]
fn an_answered_store_asks_helper_still_closing_is_dropped_once_its_close_lands() {
    let mut program = serde_json::to_value(stateful_driver_program(false)).unwrap();
    let helper = &mut program["orbitals"][1]["traits"][1]["stateMachine"];
    helper["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "CLOSED", "name": "CLOSED" }));
    let transitions = helper["transitions"].as_array_mut().unwrap();
    transitions[0]["effects"].as_array_mut().unwrap().push(serde_json::json!(["call-service", "svc", "close", {},
        { "key": "@payload.key", "emit": { "success": "CLOSED", "failure": "CLOSED" } }]));
    transitions.push(serde_json::json!({ "from": "idle", "to": "idle", "event": "CLOSED", "effects": [] }));
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, asked) = (Arc::clone(&host_rows), Arc::clone(&asked));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            asked.lock().unwrap().push(format!("{request:?}"));
            match request {
                IoRequest::CallService { .. } => orbital_core_runtime::resumable::IoAnswer::ServiceDeferred,
                other => BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(other),
            }
        })
    });
    let payload: Value = from_json_value(&serde_json::json!({ "id": "t1" })).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, "LOOK", payload).unwrap();
    let pending = kernel.pending_asks();
    assert!(!pending.is_empty(), "the helper's close is in flight: asked {:?}", asked.lock().unwrap());
    let seen = EventResponse::from_process_results(&outcomes, "Desk", "LOOK").effect_results;
    assert!(seen.iter().flatten().any(|r| r.target.as_deref() == Some("SEEN")), "the fetch read its row: {seen:?}");
    for close in &pending {
        assert!(kernel.program_turn().get_state("RowsHelper", Some(&close.key)).is_some(), "the helper waits for its close: {close:?}");
        crate::support::until("control: the driver itself goes while its helper waits", || kernel.program_turn().get_state("RowsDriver", Some(&close.key)).is_none());
    }
    for close in &pending {
        let closed: Value = from_json_value(&serde_json::json!({ "key": close.key })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "RowsHelper", Some(&close.key), "CLOSED", closed).unwrap();
        crate::support::until("the close landed and the helper went", || kernel.program_turn().get_state("RowsHelper", Some(&close.key)).is_none());
    }
}

// `persist delete … { where: (fn row …) }`: ONE conditional op; a row the guard rejects is `not-found` (EXEC-STEP-8).
fn guarded_take(id: &str, guarded: bool) -> serde_json::Value {
    let program = store_program_seeded(false, false);
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::config(),
    );
    kernel.register_schema(program).unwrap();
    for (row, used) in [("t1", false), ("t2", true)] {
        let data: Value = from_json_value(&(serde_json::json!({ "id": row, "used": used }))).unwrap();
        kernel_create(&kernel, &data);
    }
    let payload: Value = from_json_value(&(serde_json::json!({ "id": id }))).unwrap();
    let event = if guarded { "TAKE_UNUSED" } else { "TAKE" };
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, event, payload).unwrap();
    let response = EventResponse::from_process_results(&outcomes, "Desk", event);
    let results: Vec<serde_json::Value> =
        response.effect_results.iter().flatten().map(|r| serde_json::to_value(r).unwrap()).collect();
    persist_wire(&results).clone()
}

fn kernel_create(kernel: &RuntimeKernel, data: &Value) {
    kernel.entity_source().create("Ticket", data).unwrap();
}

#[test]
fn a_where_guard_deletes_a_matching_row_and_reports_a_rejected_one_not_found() {
    let taken = guarded_take("t1", true);
    assert_eq!(taken["success"], true, "{taken}");
    let rejected = guarded_take("t2", true);
    assert_eq!((rejected["success"].as_bool(), rejected["code"].as_str()), (Some(false), Some("not-found")), "{rejected}");
    let control = guarded_take("t2", false);
    assert_eq!(control["success"], true, "{control}");
}

#[test]
fn a_bound_entitys_guarded_take_sends_the_compiled_guard_to_its_driver() {
    let (results, asked) = store_run_program(store_program(true), true, "TAKE_UNUSED", "t1");
    assert_eq!(persist_wire(&results)["success"], true, "{results:?}");
    let batches = mirrored_batches(&asked);
    let deletes: Vec<&serde_json::Value> =
        batches.iter().flat_map(|b| b["ops"].as_array().unwrap()).filter(|op| op["kind"] == "delete").collect();
    assert_eq!(deletes.len(), 1, "{batches:?}");
    assert_eq!(deletes[0]["guard"], serde_json::json!({ "kind": "compare", "field": "used", "op": "==", "value": false }), "{batches:?}");
    let (_, unguarded) = store_run_program(store_program(true), true, "TAKE", "t1");
    let plain: Vec<serde_json::Value> = mirrored_batches(&unguarded);
    assert!(plain.iter().flat_map(|b| b["ops"].as_array().unwrap().clone()).all(|op| op.get("guard").is_none()), "{plain:?}");
}

// EXEC-STORE-6: an entity that declares `@index` paths bound to a driver whose `queryCapabilities.indexes` is
// `runtime` or `deploy` has them sent to the driver once, as one ROWS_ENSURE_INDEXES, before its first row ask.
fn indexed_store_program(realization: Option<&str>, ensure_fails: bool) -> OrbitalSchema {
    from_json_value(&indexed_store_json(realization, ensure_fails)).unwrap()
}

fn indexed_store_json(realization: Option<&str>, ensure_fails: bool) -> serde_json::Value {
    let mut program = store_program_json(true, false, Some(true));
    program["orbitals"][0]["entity"]["fields"]
        .as_array_mut()
        .unwrap()
        .extend([serde_json::json!({ "name": "status", "type": "string" }), serde_json::json!({ "name": "owner", "type": "string" })]);
    program["orbitals"][0]["entity"]["indexes"] =
        serde_json::json!([{ "fields": ["status"] }, { "fields": ["owner", "status"], "orderBy": "id:desc" }]);
    let mut capabilities = serde_json::to_value(orbital_core_runtime::row_query::QueryCapabilities::full()).unwrap();
    if let Some(realization) = realization {
        capabilities["indexes"] = serde_json::json!(realization);
    }
    program["orbitals"][1]["config"] = serde_json::json!({ "queryCapabilities": { "type": "QueryCapabilities", "default": capabilities } });
    let driver = &mut program["orbitals"][1]["traits"][0]["stateMachine"];
    driver["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": "ROWS_ENSURE_INDEXES", "name": "ROWS_ENSURE_INDEXES" }));
    let effects = if ensure_fails {
        serde_json::json!([["emit", "STORE_FAILED", { "key": "@payload.key", "message": "cannot create index" }]])
    } else {
        serde_json::json!([
            ["persist", "create", "Mirror", { "id": "@payload.key", "batch": { "entityType": "@payload.entityType", "indexes": "@payload.indexes" } }],
            ["emit", "ROWS_INDEXES_ENSURED", { "key": "@payload.key" }]
        ])
    };
    driver["transitions"].as_array_mut().unwrap().push(
        serde_json::json!({ "from": "ready", "to": "ready", "event": "ROWS_ENSURE_INDEXES", "effects": effects }),
    );
    program
}

/// The effect results of each event, in order, and every request the host was asked, over one kernel.
fn run_events(program: OrbitalSchema, events: &[&str]) -> (Vec<Vec<serde_json::Value>>, Vec<IoRequest>) {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(program).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, asked) = (Arc::clone(&host_rows), Arc::clone(&asked));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            asked.lock().unwrap().push(request.clone());
            BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request)
        })
    });
    let mut results = Vec::new();
    for event in events {
        let payload: Value = from_json_value(&(serde_json::json!({ "id": "t1" }))).unwrap();
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, event, payload).unwrap_or_else(|e| panic!("{event}: {e:?}"));
        results.push(
            EventResponse::from_process_results(&outcomes, "Desk", event)
                .effect_results
                .iter()
                .flatten()
                .map(|r| serde_json::to_value(r).unwrap())
                .collect(),
        );
    }
    let asked = asked.lock().unwrap().clone();
    (results, asked)
}

fn ensured(asked: &[IoRequest]) -> Vec<serde_json::Value> {
    mirrored_batches(asked).into_iter().filter(|b| b.get("indexes").is_some()).collect()
}

fn declared_paths() -> serde_json::Value {
    serde_json::json!([{ "fields": ["status"] }, { "fields": ["owner", "status"], "orderBy": "id:desc" }])
}

fn saw(results: &[serde_json::Value], target: &str) -> bool {
    results.iter().any(|r| r["target"] == target)
}

#[test]
fn a_runtime_driver_is_sent_the_declared_paths_once_before_the_first_row_ask() {
    let (results, asked) = run_events(indexed_store_program(Some("runtime"), false), &["LOOK"]);
    let sent = ensured(&asked);
    assert_eq!(sent.len(), 1, "{asked:?}");
    assert_eq!((sent[0]["entityType"].as_str(), &sent[0]["indexes"]), (Some("Ticket"), &declared_paths()));
    assert!(saw(&results[0], "SEEN"), "{results:?}");
}

#[test]
fn a_deploy_driver_is_sent_the_declared_paths_too() {
    let (_, asked) = run_events(indexed_store_program(Some("deploy"), false), &["LOOK"]);
    assert_eq!(ensured(&asked).len(), 1, "{asked:?}");
}

#[test]
fn a_driver_declaring_its_capabilities_on_its_driver_trait_is_sent_the_declared_paths() {
    let mut program = indexed_store_json(Some("deploy"), false);
    let mut config = program["orbitals"][1]["config"].take();
    // Lowering quotes a list whose head reads as an operator: `compareOps: ["==", "<"]` is `["list", "==", "<"]`.
    config["queryCapabilities"]["default"]["compareOps"] = serde_json::json!(["list", "==", "<"]);
    program["orbitals"][1]["traits"][0]["config"] = config;
    let (_, asked) = run_events(from_json_value(&program).unwrap(), &["LOOK"]);
    assert_eq!(ensured(&asked).len(), 1, "{asked:?}");
}

#[test]
fn a_host_declaration_never_replaces_the_capabilities_a_store_driver_declares_for_its_entity() {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::config(),
    );
    kernel.register_schema(indexed_store_program(Some("deploy"), false)).unwrap();
    let declared = kernel.query_capabilities("Ticket").expect("the driver's declaration");
    let mut host = orbital_core_runtime::row_query::QueryCapabilities::full();
    host.indexes = None;
    host.window = false;
    kernel.set_query_capabilities("Ticket", host.clone());
    assert_eq!(kernel.query_capabilities("Ticket"), Some(declared), "the store-bound entity keeps the driver's");
    kernel.set_query_capabilities("Mirror", host.clone());
    assert_eq!(kernel.query_capabilities("Mirror"), Some(host), "control: an entity no driver binds takes the host's");
}

#[test]
fn a_replayed_step_and_later_dispatches_do_not_resend_the_ensure() {
    let (results, asked) = run_events(indexed_store_program(Some("runtime"), false), &["LOOK", "LOOK", "TAKE"]);
    assert_eq!(ensured(&asked).len(), 1, "{asked:?}");
    assert!(results.iter().all(|r| !r.is_empty()), "{results:?}");
}

#[test]
fn control_a_driver_declaring_none_is_sent_no_ensure() {
    let (results, asked) = run_events(indexed_store_program(Some("none"), false), &["LOOK"]);
    assert!(ensured(&asked).is_empty(), "{asked:?}");
    assert!(saw(&results[0], "SEEN"), "{results:?}");
}

#[test]
fn control_a_driver_declaring_nothing_is_sent_no_ensure() {
    let (_, asked) = run_events(indexed_store_program(None, false), &["LOOK"]);
    assert!(ensured(&asked).is_empty(), "{asked:?}");
}

#[test]
fn control_an_entity_declaring_no_paths_is_sent_no_ensure() {
    let (_, asked) = run_events(
        from_json_value(&({
            let mut p = store_program_json(true, false, Some(true));
            let mut c = serde_json::to_value(orbital_core_runtime::row_query::QueryCapabilities::full()).unwrap();
            c["indexes"] = serde_json::json!("runtime");
            p["orbitals"][1]["config"] = serde_json::json!({ "queryCapabilities": { "type": "QueryCapabilities", "default": c } });
            p
        }))
        .unwrap(),
        &["LOOK"],
    );
    assert!(ensured(&asked).is_empty(), "{asked:?}");
}

#[test]
fn a_failed_ensure_fails_the_first_row_ask_with_the_named_error_and_scans_nothing() {
    let (results, _) = run_events(indexed_store_program(Some("runtime"), true), &["LOOK"]);
    assert!(saw(&results[0], "UNSEEN") && !saw(&results[0], "SEEN"), "{results:?}");
    let text = serde_json::to_string(&results[0]).unwrap();
    assert!(text.contains("could not ensure the indexes of Ticket: cannot create index"), "{text}");
}

// EXEC-STORE-6: nothing of the driver handles the verb, so its indexes were never made: no row ask scans without them.
#[test]
fn a_driver_that_handles_no_ensure_fails_every_row_ask_by_name() {
    let mut program = indexed_store_json(Some("runtime"), false);
    program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().retain(|t| t["event"] != "ROWS_ENSURE_INDEXES");
    let (results, _) = run_events(from_json_value(&program).unwrap(), &["LOOK", "TAKE"]);
    for result in &results {
        let text = serde_json::to_string(result).unwrap();
        assert!(text.contains("could not ensure the indexes of Ticket"), "{text}");
    }
}

/// A failing ensure that still mirrors its batch, so the host sees each time the driver ran the ensure verb.
fn counted_failing_ensure_program() -> OrbitalSchema {
    let mut program = indexed_store_json(Some("runtime"), true);
    let transitions = program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    let ensure = transitions.iter_mut().find(|t| t["event"] == "ROWS_ENSURE_INDEXES").unwrap();
    ensure["effects"] = serde_json::json!([
        ["persist", "create", "Mirror", { "id": "@payload.key", "batch": { "entityType": "@payload.entityType", "indexes": "@payload.indexes" } }],
        ["emit", "STORE_FAILED", { "key": "@payload.key", "message": "cannot create index" }]
    ]);
    from_json_value(&program).unwrap()
}

/// The ensure verb ran once per `ensured` mirror batch the host was asked to create (G-ORBITAL-CORE-348): a failed
/// ensure stays registered, so each run asks it again until a driver answers it.
#[test]
fn a_failed_ensure_is_asked_again_by_every_run() {
    let (results, asked) = run_events(counted_failing_ensure_program(), &["TAKE", "TAKE", "TAKE"]);
    assert_eq!(ensured(&asked).len(), 3, "{asked:?}");
    for result in &results {
        let text = serde_json::to_string(result).unwrap();
        assert!(text.contains("could not ensure the indexes"), "{text}");
    }
}

/// An ensure that reads a host file before it answers, so the answer comes after the driver's own host ask.
fn deferred_ensure_program() -> OrbitalSchema {
    let mut program = indexed_store_json(Some("runtime"), false);
    let driver = &mut program["orbitals"][1]["traits"][0]["stateMachine"];
    driver["states"].as_array_mut().unwrap().push(serde_json::json!({ "name": "ensuring" }));
    for key in ["RD_FILE", "RD_FILE_FAILED"] {
        driver["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": key, "name": key }));
    }
    let transitions = driver["transitions"].as_array_mut().unwrap();
    transitions.retain(|t| t["event"] != "ROWS_ENSURE_INDEXES");
    transitions.push(serde_json::json!({ "from": "ready", "to": "ensuring", "event": "ROWS_ENSURE_INDEXES",
        "effects": [
            ["persist", "create", "Mirror", { "id": "@payload.key", "batch": { "entityType": "@payload.entityType", "indexes": "@payload.indexes" } }],
            ["os/read-file", { "anchor": "cwd", "path": "rows/Ticket.json" }, { "emit": { "success": "RD_FILE", "failure": "RD_FILE_FAILED" } }]
        ] }));
    for event in ["RD_FILE", "RD_FILE_FAILED"] {
        transitions.push(serde_json::json!({ "from": "ensuring", "to": "ready", "event": event,
            "effects": [["emit", "ROWS_INDEXES_ENSURED", { "key": "@entity.id" }]] }));
    }
    program["osGrants"] = serde_json::json!({ "anchored": { "fs": [{ "anchor": "cwd", "glob": "rows/**", "modes": ["read"] }] } });
    from_json_value(&program).unwrap()
}

// G-CROSS-606: an ensure whose answer waits on the driver's own host I/O is asked once and the write that needed it passes.
#[test]
fn an_ensure_that_waits_on_host_io_is_asked_once_and_the_write_waiting_on_it_passes() {
    let (results, asked) = run_events(deferred_ensure_program(), &["TAKE", "TAKE"]);
    assert_eq!(ensured(&asked).len(), 1, "{asked:?}");
    for result in &results {
        let text = serde_json::to_string(result).unwrap();
        assert!(!text.contains("could not ensure the indexes") && !result.is_empty(), "{text}");
    }
}

#[test]
fn control_a_successful_ensure_is_asked_once_and_writes_pass() {
    let (results, asked) = run_events(indexed_store_program(Some("runtime"), false), &["TAKE", "TAKE", "TAKE"]);
    assert_eq!(ensured(&asked).len(), 1, "{asked:?}");
    for result in &results {
        let text = serde_json::to_string(result).unwrap();
        assert!(!text.contains("could not ensure the indexes") && !result.is_empty(), "{text}");
    }
}

// EXEC-STORE-4: a driver that reads a host file before replying (std-row-store-file: ROW_READ, then os/read-file,
// then ROW_FOUND from the read's route) answers the ask; the reply arrives after the driver's own host ask.
fn file_reading_driver_program() -> OrbitalSchema {
    let mut program = store_program_json(true, false, None);
    let driver = &mut program["orbitals"][1]["traits"][0]["stateMachine"];
    driver["states"].as_array_mut().unwrap().push(serde_json::json!({ "name": "loading" }));
    for key in ["RD_FILE", "RD_FILE_FAILED"] {
        driver["events"].as_array_mut().unwrap().push(serde_json::json!({ "key": key, "name": key }));
    }
    let transitions = driver["transitions"].as_array_mut().unwrap();
    transitions.retain(|t| t["event"] != "ROW_READ");
    transitions.push(serde_json::json!({ "from": "ready", "to": "loading", "event": "ROW_READ",
        "effects": [["os/read-file", { "anchor": "cwd", "path": "rows/Ticket.json" }, { "emit": { "success": "RD_FILE", "failure": "RD_FILE_FAILED" } }]] }));
    transitions.push(serde_json::json!({ "from": "loading", "to": "ready", "event": "RD_FILE_FAILED",
        "effects": [["emit", "ROW_FOUND", { "key": "@entity.id", "row": { "id": "t1", "used": false } }]] }));
    transitions.push(serde_json::json!({ "from": "loading", "to": "ready", "event": "RD_FILE",
        "effects": [["emit", "ROW_FOUND", { "key": "@entity.id", "row": { "id": "t1", "used": true } }]] }));
    program["osGrants"] = serde_json::json!({ "anchored": { "fs": [{ "anchor": "cwd", "glob": "rows/**", "modes": ["read"] }] } });
    from_json_value(&program).unwrap()
}

// EXEC-CONC-3 (P-058 W19b-2): a store driver's frame turn that asks the host for a row or a file parks in its frame, and
// the I/O pool answers the ask; the scheduler thread running the frame never waits on raw I/O itself.
#[test]
fn a_store_calls_host_asks_are_answered_on_the_io_pool_never_on_its_scheduler_thread() {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::threads_config());
    kernel.register_schema(file_reading_driver_program()).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let answered_on = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, answered_on) = (Arc::clone(&host_rows), Arc::clone(&answered_on));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            let file = matches!(request, IoRequest::Os { op: orbital_core_base::os::OsOp::ReadFile, .. });
            answered_on.lock().unwrap().push((file, std::thread::current().name().unwrap_or_default().to_string()));
            BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request)
        })
    });
    let payload: Value = from_json_value(&(serde_json::json!({ "id": "t1" }))).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Desk", None, "LOOK", payload).unwrap();
    let answered_on = answered_on.lock().unwrap().clone();
    assert!(answered_on.iter().any(|(file, _)| *file), "the driver's file read reached the host: {answered_on:?}");
    assert!(answered_on.iter().all(|(_, thread)| thread == "dispatch-worker"), "a frame's host ask was answered off the dispatch lane: {answered_on:?}");
}

#[test]
fn a_driver_that_reads_a_host_file_before_replying_answers_the_fetch() {
    let (seen, asked) = store_run_program(file_reading_driver_program(), true, "LOOK", "t1");
    assert!(
        asked.iter().any(|r| matches!(r, IoRequest::Os { op: orbital_core_base::os::OsOp::ReadFile, .. })),
        "the driver's file read reached the host: {asked:?}"
    );
    assert!(seen.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "{seen:?}");
    let control = store_run(true, "LOOK", "t1");
    assert!(control.iter().any(|r| r["effect"] == "emit" && r["target"] == "SEEN"), "control: a driver that replies at once: {control:?}");
}

struct PanicOnMirror {
    inner: InMemoryEntityCache,
    armed: std::sync::atomic::AtomicBool,
}

impl PanicOnMirror {
    fn trip(&self, entity_type: &str) {
        if entity_type == "Mirror" && self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            panic!("the source's read panicked");
        }
    }
}

impl EntitySource for PanicOnMirror {
    fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
        self.trip(entity_type);
        self.inner.read(entity_type, id)
    }
    fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
        self.inner.write(entity_type, id, data)
    }
    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
        self.inner.create(entity_type, data)
    }
    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
        self.inner.delete(entity_type, id)
    }
    fn clear(&self) -> Result<(), String> {
        self.inner.clear()
    }
    fn count(&self) -> Result<usize, String> {
        self.inner.count()
    }
    fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
        self.trip(entity_type);
        self.inner.list(entity_type)
    }
}

// A host answers every ask a driver makes (the kernel reads no source itself): a host answer that panics ends the resolve it
// was answering with no row, never a hang, and the kernel goes on to serve the next request.
#[test]
fn a_resolve_whose_host_source_read_panics_leaves_the_kernel_serving_the_next_request() {
    use orbital_core_runtime::resumable::{IoReply, ResolveProgress};
    let bound = std::time::Duration::from_secs(10);
    let source = Arc::new(PanicOnMirror { inner: InMemoryEntityCache::new(), armed: std::sync::atomic::AtomicBool::new(true) });
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::threads_config());
    kernel.register_schema(store_program(true)).unwrap();
    let _sink = crate::support::hosted(&kernel, {
        let source = Arc::clone(&source);
        crate::support::answers(move |_: &_, request: &IoRequest| BlockingHost { source: source.as_ref(), service: None, substrate: None }.answer(request))
    });
    let reference: orbital_core_base::row_set::RowSetRef = from_json_value(&(serde_json::json!({ "entityType": "Ticket", "ids": ["t1"], "total": 1, "query": {} }))).unwrap();
    let host = |request: &IoRequest| BlockingHost { source: source.as_ref(), service: None, substrate: None }.answer(request);
    let resolve = || -> Result<orbital_core_runtime::row_query::RowPage, String> {
        let mut progress = kernel.program_turn().start_resolve_rows(&reference, None).map_err(|e| e.to_string())?;
        loop {
            match progress {
                ResolveProgress::Done(page) => return Ok(page),
                ResolveProgress::Await { continuation, requests } => {
                    if requests.is_empty() {
                        let (landed, wait) = std::sync::mpsc::channel();
                        continuation.when_reply_ready(Box::new(move || { let _ = landed.send(()); }));
                        wait.recv_timeout(bound).unwrap_or_else(|_| panic!("the resolve's store ask never answered within {bound:?}"));
                    }
                    let replies = requests.iter().map(|ask| IoReply { id: ask.id, answer: host(&ask.request) }).collect();
                    progress = kernel.program_turn().resume_resolve_rows(continuation, replies).map_err(|e| e.to_string())?;
                }
            }
        }
    };
    let first = resolve();
    assert!(first.as_ref().map_or(true, |page| page.rows.is_empty()), "the driver's Mirror read panicked in the host's answer, so no row: {first:?}");
    source.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    let page = resolve().expect("control: the kernel serves the next request");
    assert_eq!(page.rows.len(), 1, "{page:?}");
}

// EXEC-STORE-6: a driver declaring `schema` keeps a typed table per entity, so its ensure carries the entity's stored
// fields with their declared types, and is sent even when the entity declares no `@index` path.
fn schema_store_program(schema: Option<bool>, paths: bool) -> OrbitalSchema {
    let mut program = indexed_store_json(Some("runtime"), false);
    let fields = program["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap();
    fields.push(serde_json::json!({ "name": "seenAt", "type": "instant" }));
    fields.push(serde_json::json!({ "name": "watchers", "type": "relation", "relation": { "entity": "Ticket", "cardinality": "many" } }));
    fields.push(serde_json::json!({ "name": "label", "type": "string", "derived": ["str/upper", "@entity.status"] }));
    if !paths {
        program["orbitals"][0]["entity"].as_object_mut().unwrap().remove("indexes");
    }
    if let Some(schema) = schema {
        program["orbitals"][1]["config"]["queryCapabilities"]["default"]["schema"] = serde_json::json!(schema);
    }
    let transitions = program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    let ensure = transitions.iter_mut().find(|t| t["event"] == "ROWS_ENSURE_INDEXES").unwrap();
    ensure["effects"][0][3]["batch"]["fields"] = serde_json::json!("@payload.fields");
    from_json_value(&program).unwrap()
}

fn declared_columns() -> serde_json::Value {
    serde_json::json!([
        { "name": "id", "type": "string" }, { "name": "used", "type": "boolean" },
        { "name": "status", "type": "string" }, { "name": "owner", "type": "string" },
        { "name": "seenAt", "type": "instant" }, { "name": "watchers", "type": "relation", "many": true },
        { "name": "label", "type": "string" }
    ])
}

#[test]
fn a_schema_driver_is_sent_the_stored_fields_with_the_declared_paths() {
    let (results, asked) = run_events(schema_store_program(Some(true), true), &["LOOK"]);
    let sent = ensured(&asked);
    assert_eq!(sent.len(), 1, "{asked:?}");
    assert_eq!((&sent[0]["indexes"], &sent[0]["fields"]), (&declared_paths(), &declared_columns()));
    assert!(saw(&results[0], "SEEN"), "{results:?}");
}

#[test]
fn a_schema_driver_is_sent_the_stored_fields_for_an_entity_declaring_no_paths() {
    let (results, asked) = run_events(schema_store_program(Some(true), false), &["LOOK", "LOOK"]);
    let sent = ensured(&asked);
    assert_eq!(sent.len(), 1, "{asked:?}");
    assert_eq!((&sent[0]["indexes"], &sent[0]["fields"]), (&serde_json::json!([]), &declared_columns()));
    assert!(results.iter().all(|r| saw(r, "SEEN")), "{results:?}");
}

// P-074: a relation field is sent as its stored column only; the kernel hands no foreign key or delete rule to a driver,
// whatever the relation declares (the write barrier is std-relation-guard's).
fn related_columns() -> Vec<serde_json::Value> {
    let mut program = serde_json::to_value(schema_store_program(Some(true), true)).unwrap();
    let fields = program["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap();
    fields.push(serde_json::json!({ "name": "parent", "type": "relation", "relation": { "entity": "Ticket", "cardinality": "one", "onDelete": "cascade" } }));
    fields.push(serde_json::json!({ "name": "holder", "type": "relation", "relation": { "entity": "Ticket", "cardinality": "one" } }));
    fields.push(serde_json::json!({ "name": "person", "type": "relation", "relation": { "entity": "Person", "cardinality": "one" } }));
    let (_, asked) = run_events(from_json_value(&program).unwrap(), &["LOOK"]);
    let sent = ensured(&asked);
    assert_eq!(sent.len(), 1, "{asked:?}");
    sent[0]["fields"].as_array().unwrap().clone()
}

fn column<'a>(columns: &'a [serde_json::Value], name: &str) -> &'a serde_json::Value {
    columns.iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{name} not sent: {columns:?}"))
}

#[test]
fn a_to_one_relation_the_same_driver_keeps_is_sent_with_no_reference_and_no_delete_rule() {
    let columns = related_columns();
    for name in ["parent", "holder", "person", "watchers"] {
        assert!(column(&columns, name).get("references").is_none(), "{name}: {columns:?}");
    }
}

#[test]
fn control_a_relation_column_is_still_sent_with_its_declared_type() {
    let columns = related_columns();
    assert_eq!(column(&columns, "parent")["type"], "relation");
    assert_eq!(column(&columns, "watchers")["many"], true);
}

#[test]
fn control_a_driver_declaring_no_schema_is_sent_paths_without_fields() {
    for schema in [None, Some(false)] {
        let (_, asked) = run_events(schema_store_program(schema, true), &["LOOK"]);
        let sent = ensured(&asked);
        assert_eq!(sent.len(), 1, "{asked:?}");
        assert!(sent[0].get("fields").is_none_or(|f| f.is_null()), "{sent:?}");
    }
}

#[test]
fn control_a_driver_declaring_no_schema_is_sent_nothing_for_an_entity_declaring_no_paths() {
    let (_, asked) = run_events(schema_store_program(Some(false), false), &["LOOK"]);
    assert!(ensured(&asked).is_empty(), "{asked:?}");
}

// EXEC-STORE-6, a program registered after the one that declares the driver (a lazy page's program): its entity is
// bound to that driver by name, so the driver's declared capabilities hold for it too and its paths are ensured.
fn later_program(indexed: bool) -> OrbitalSchema {
    let mut note = serde_json::json!({ "name": "Note", "persistence": "persistent", "store": "Rows",
        "fields": [{ "name": "id", "type": "string" }, { "name": "status", "type": "string" }] });
    if indexed {
        note["indexes"] = serde_json::json!([{ "fields": ["status"] }]);
    }
    from_json_value(&serde_json::json!({ "name": "later-notes", "typeContractVersion": 1, "orbitals": [
        { "name": "Notes", "pages": [], "entity": note, "traits": [{ "name": "NoteDesk", "linkedEntity": "Note",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "LOOK_NOTE", "name": "LOOK_NOTE" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LOOK_NOTE", "effects": [["fetch", "Note",
                    { "id": "@payload.id", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] }] } }] }
    ] }))
    .unwrap()
}

fn ensured_after_a_later_program(indexed: bool) -> Vec<serde_json::Value> {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.register_schema(indexed_store_program(Some("runtime"), false)).unwrap();
    kernel.register_schema(later_program(indexed)).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, asked) = (Arc::clone(&host_rows), Arc::clone(&asked));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            asked.lock().unwrap().push(request.clone());
            BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request)
        })
    });
    let payload: Value = from_json_value(&(serde_json::json!({ "id": "n1" }))).unwrap();
    crate::support::door::run(&kernel.program_turn(), "NoteDesk", None, "LOOK_NOTE", payload).unwrap();
    let asked = asked.lock().unwrap().clone();
    ensured(&asked).into_iter().filter(|b| b["entityType"] == "Note").collect()
}

#[test]
fn a_later_programs_entity_bound_to_an_earlier_programs_driver_is_sent_its_declared_paths() {
    let sent = ensured_after_a_later_program(true);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["indexes"], serde_json::json!([{ "fields": ["status"] }]));
}

#[test]
fn control_a_later_programs_entity_with_no_paths_is_sent_none() {
    assert!(ensured_after_a_later_program(false).is_empty());
}

// EXEC-STORE-6, a lazy program loaded by a delivery in the middle of a run (G-CROSS-1221): the run took its seeds
// before the entity was bound, so the ensure still goes to the driver ahead of that entity's first row ask.
struct LaterFile;

impl orbital_core_runtime::kernel::lazy::LazySource for LaterFile {
    fn read(&self, _file: &str) -> Result<orbital_core_runtime::kernel::lazy::LazyProgram, String> {
        let mut schema = serde_json::to_value(later_program(true)).unwrap();
        schema["orbitals"][0]["traits"][0]["listens"] =
            serde_json::json!([{ "event": "PING", "triggers": "LOOK_NOTE", "source": { "kind": "any" }, "payloadMapping": { "id": "n1" } }]);
        Ok(orbital_core_runtime::kernel::lazy::LazyProgram { schema: from_json_value(&schema).unwrap() })
    }
}

#[test]
fn a_program_loaded_in_the_middle_of_a_run_has_its_paths_ensured_in_that_run() {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::threads_config(),
    );
    kernel.set_lazy_source(Arc::new(LaterFile));
    let mut importer = indexed_store_json(Some("runtime"), false);
    importer["orbitals"].as_array_mut().unwrap().push(serde_json::json!({
        "name": "Source", "pages": [], "entity": { "name": "Ping", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Emitter", "emits": [{ "event": "PING" }], "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO", "name": "GO" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", {}]] }] } }]
    }));
    importer["lazyPages"] = serde_json::json!([{ "path": "/notes", "name": "NotesPage", "orbital": "Notes", "orbRef": "lazy/Notes.orb",
        "traits": [{ "name": "NoteDesk", "dispatchMode": "persistedAwaited", "backgroundTicks": false, "embeds": [],
            "listens": [{ "event": "PING", "triggers": "LOOK_NOTE", "source": { "kind": "any" } }] }] }]);
    kernel.register_schema(from_json_value(&importer).unwrap()).unwrap();
    let host_rows = Arc::new(InMemoryEntityCache::new());
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sink = crate::support::hosted(&kernel, {
        let (host_rows, asked) = (Arc::clone(&host_rows), Arc::clone(&asked));
        crate::support::answers(move |_: &_, request: &IoRequest| {
            asked.lock().unwrap().push(request.clone());
            BlockingHost { source: &*host_rows, service: None, substrate: None }.answer(request)
        })
    });
    crate::support::door::run(&kernel.program_turn(), "Emitter", None, "GO", Value::Null).unwrap();
    let asked = asked.lock().unwrap().clone();
    let notes: Vec<_> = ensured(&asked).into_iter().filter(|b| b["entityType"] == "Note").collect();
    assert_eq!(notes.len(), 1, "{asked:?}");
}
