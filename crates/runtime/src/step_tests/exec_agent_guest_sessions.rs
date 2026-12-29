// EXEC-CONC-7 guest sessions: `program/open` runs a program value as a guest kernel the opener's kernel keeps, with
// its own rows; `program/dispatch` and `program/inputs` reach it by its handle; `program/close` ends it.
use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::InMemoryEntityCache;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

fn guest() -> serde_json::Value {
    json!({
        "name": "Diary",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Diary",
            "entity": { "name": "DiaryNote", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "diary_notes", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
            "traits": [{
                "name": "DiaryList",
                "linkedEntity": "DiaryNote",
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [
                            ["fetch", "DiaryNote", { "emit": { "success": "NOTES_LOADED", "failure": "NOTES_FAILED" } }],
                            ["render-ui", "main", { "type": "typography", "content": "Reading the diary" }]
                        ] },
                        { "from": "loading", "to": "ready", "event": "NOTES_LOADED", "effects": [
                            ["render-ui", "main", { "type": "stack", "children": [
                                { "type": "typography", "content": "The diary is read" },
                                { "type": "button", "label": "Add", "action": "ADD", "actionPayload": { "text": "clicked" } },
                                { "type": "date-range-selector", "onSelect": "PICK_RANGE" }
                            ] }]
                        ] },
                        { "from": "loading", "to": "loading", "event": "NOTES_FAILED", "effects": [
                            ["render-ui", "main", { "type": "typography", "content": "The diary could not be read" }]
                        ] },
                        { "from": "ready", "to": "ready", "event": "ADD", "effects": [
                            ["persist", "create", "DiaryNote", { "text": "@payload.text" }],
                            ["render-ui", "main", { "type": "typography", "content": "A note was added" }]
                        ] },
                        { "from": "ready", "to": "ready", "event": "LEAVE", "effects": [["navigate", "/diary"]] }
                    ]
                }
            }],
            "pages": [{ "name": "DiaryPage", "path": "/diary", "traits": [{ "ref": "DiaryList" }] }]
        }]
    })
}

const EMIT: &str = r#"{ "success": "ANSWERED", "failure": "REFUSED" }"#;

fn emit() -> serde_json::Value {
    from_json_str(EMIT).unwrap()
}

/// An opener whose `GO` runs `effect`; `ANSWERED` keeps the answer, `REFUSED` the failure, `OPENED` the guest handle.
fn opener(transitions: serde_json::Value) -> Arc<RuntimeKernel> {
    opener_granted(transitions, serde_json::Value::Null)
}

/// [`opener`] whose program declares `os_grants` (null: none).
fn opener_granted(transitions: serde_json::Value, os_grants: serde_json::Value) -> Arc<RuntimeKernel> {
    opener_configured(transitions, os_grants, KernelConfig::new(crate::support::SCHEDULER))
}

fn opener_configured(transitions: serde_json::Value, os_grants: serde_json::Value, config: KernelConfig) -> Arc<RuntimeKernel> {
    opener_egressing(transitions, os_grants, serde_json::Value::Null, config)
}

/// [`opener_configured`] whose program declares `egress` (null: none).
fn opener_egressing(transitions: serde_json::Value, os_grants: serde_json::Value, egress: serde_json::Value, config: KernelConfig) -> Arc<RuntimeKernel> {
    opener_loaded(transitions, os_grants, egress, config).unwrap()
}

/// [`opener_egressing`] with the registration's refusal kept.
fn opener_loaded(
    transitions: serde_json::Value,
    os_grants: serde_json::Value,
    egress: serde_json::Value,
    config: KernelConfig,
) -> Result<Arc<RuntimeKernel>, String> {
    let schema = opener_schema(transitions, os_grants, egress);
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()),
        config,
    );
    kernel.register_schema(schema).map_err(|refusal| format!("{refusal:?}"))?;
    Ok(kernel)
}

fn opener_schema(transitions: serde_json::Value, os_grants: serde_json::Value, egress: serde_json::Value) -> OrbitalSchema {
    let mut all = vec![
        json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], ["set", "@entity.got", "@payload.value"]] }),
        json!({ "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] }),
        json!({ "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }),
    ];
    all.extend(transitions.as_array().unwrap().iter().cloned());
    let mut program = json!({
        "name": "Playground",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener",
                "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": all }
            }]
        }]
    });
    if !os_grants.is_null() {
        program["osGrants"] = os_grants;
    }
    if !egress.is_null() {
        program["egress"] = egress;
    }
    from_json_value(&program).unwrap()
}

fn open_transition() -> serde_json::Value {
    json!({ "from": "idle", "to": "idle", "event": "GO", "effects": [
        ["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]
    ] })
}

fn entity(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap()
}

fn entity_in(kernel: &RuntimeKernel, session: &str) -> serde_json::Value {
    serde_json::to_value(&kernel.host_turn(Some(session)).snapshot_trait("Opener", None).entity).unwrap()
}

fn run(kernel: &RuntimeKernel, event: &str) -> serde_json::Value {
    let payload = if event == "GO" {
        from_json_value(&json!({ "program": guest() })).unwrap()
    } else {
        Value::Null
    };
    crate::support::door::run(&kernel.program_turn(), "Opener", None, event, payload).unwrap();
    entity(kernel)
}

fn opened() -> (Arc<RuntimeKernel>, String, serde_json::Value) {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "ADD", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "text": "hello" }, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "LEAVE", "effects": [
            ["program/dispatch", "Diary.DiaryList.LEAVE", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "READ", "effects": [
            ["program/inputs", { "guest": "@entity.guest", "state": "Diary" }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "CLOSE", "effects": [
            ["program/close", "@entity.guest", { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "PAYLOAD_NAMES_GUEST", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "guest": "@entity.guest", "text": "x" }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "STRAY", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "text": "x" }, { "guest": "no-such-guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "READ_TREE", "effects": [
            ["program/self", { "mounted": true, "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "STRAY_TREE", "effects": [
            ["program/self", { "mounted": true, "guest": "no-such-guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "READ_PROGRAM", "effects": [
            ["program/self", { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "STRAY_PROGRAM", "effects": [
            ["program/self", { "guest": "no-such-guest", "emit": emit() }]
        ] }
    ]));
    let after = run(&kernel, "GO");
    let handle = after["guest"].as_str().unwrap_or_default().to_string();
    (kernel, handle, after)
}

fn trait_state(answer: &serde_json::Value, trait_name: &str) -> Option<String> {
    answer["state"]["traits"]
        .as_array()?
        .iter()
        .find(|t| t["trait"] == trait_name)
        .and_then(|t| t["state"].as_str())
        .map(str::to_string)
}

fn painted(answer: &serde_json::Value) -> Vec<String> {
    fn texts(node: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(text) = node["content"].as_str() {
            out.push(text.to_string());
        }
        for child in node["children"].as_array().into_iter().flatten() {
            texts(child, out);
        }
    }
    let mut out = Vec::new();
    for slot in answer["rendered"].as_array().into_iter().flatten() {
        texts(&slot["content"], &mut out);
    }
    out
}

#[test]
fn opening_a_guest_mounts_its_page_and_its_fetch_answers_from_the_guests_own_rows() {
    let (_kernel, handle, after) = opened();
    assert!(!handle.is_empty(), "a handle names the guest: {after}");
    assert_eq!(
        after["got"]["states"]["DiaryList"], "ready",
        "the INIT fetch answered, so the trait moved on: {after}"
    );
    assert!(
        painted(&after["got"]).contains(&"The diary is read".to_string()),
        "the guest's paint is answered: {after}"
    );
    assert!(
        after["got"]["rendered"].as_array().is_some_and(|r| !r.is_empty() && r.iter().all(|p| p["embedded"] == false)),
        "a paint of the page's own trait says it is not embedded: {after}"
    );
    assert!(
        after.get("refused").is_none_or(serde_json::Value::is_null),
        "control: nothing was refused: {after}"
    );
}

/// What an opener holding `grants` was refused when it read its guest's trace.
fn guest_trace_read_refusal(grants: serde_json::Value) -> String {
    let kernel = opener_granted(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "TRACE", "effects": [
            ["program/inputs", { "guest": "@entity.guest", "trace": 1 }, { "emit": emit() }]
        ] }
    ]), grants);
    let opened = run(&kernel, "GO");
    assert!(opened["guest"].is_string(), "the guest opened: {opened}");
    run(&kernel, "TRACE")["refused"]["error"].as_str().unwrap_or_default().to_string()
}

#[test]
fn a_guest_trace_read_without_the_introspect_grant_is_denied() {
    let refused = guest_trace_read_refusal(serde_json::Value::Null);
    assert!(refused.contains("reading a trace needs the grant") && refused.contains("introspect"), "{refused}");
}

#[test]
fn control_a_granted_opener_reads_its_guests_trace() {
    let refused = guest_trace_read_refusal(json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] }));
    assert!(!refused.contains("needs the grant"), "{refused}");
}

#[test]
fn an_opened_guests_kernel_answers_that_it_is_a_guest_and_its_openers_does_not() {
    let (kernel, handle, _) = opened();
    assert!(!kernel.is_guest(), "control: the program's own kernel");
    assert!(kernel.guest_kernel(&handle).expect("the guest is open").is_guest());
}

#[test]
fn a_guest_dispatch_advances_the_guest_and_answers_its_states_paint_and_outcomes() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "ADD");
    assert_eq!(after["got"]["states"]["DiaryList"], "ready", "{after}");
    assert!(
        painted(&after["got"]).contains(&"A note was added".to_string()),
        "{after}"
    );
    let outcome = &after["got"]["outcomes"][0];
    assert_eq!(
        (
            outcome["trait"].as_str(),
            outcome["event"].as_str(),
            outcome["from"].as_str(),
            outcome["to"].as_str()
        ),
        (Some("DiaryList"), Some("ADD"), Some("ready"), Some("ready")),
        "{after}"
    );
}

#[test]
fn a_guest_step_that_navigates_answers_the_route_it_asked_for() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "LEAVE");
    assert_eq!(after["got"]["navigations"], json!([{ "trait": "DiaryList", "path": "/diary" }]), "{after}");
    let added = run(&kernel, "ADD");
    assert!(added["got"].get("navigations").is_none(), "control: a step that navigates nowhere names no route: {added}");
}

fn policed_guest() -> serde_json::Value {
    let writer = |name: &str, event: &str| {
        json!({
            "name": name, "linkedEntity": "Note",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "wrote" }, { "name": "refused" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": event, "effects": [
                        ["persist", "create", "Note", { "title": "a row" }, { "emit": { "success": "WROTE", "failure": "NOT_WRITTEN" } }]
                    ] },
                    { "from": "idle", "to": "wrote", "event": "WROTE", "effects": [] },
                    { "from": "idle", "to": "refused", "event": "NOT_WRITTEN", "effects": [] }
                ]
            }
        })
    };
    json!({
        "name": "Notes",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Notes",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "create_policy": ["=", "@user.role", "manager"],
                        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [writer("Seeder", "SEED"), writer("Writer", "WRITE")],
            "pages": [{ "name": "NotesPage", "path": "/notes", "traits": [{ "ref": "Seeder" }, { "ref": "Writer" }] }]
        }]
    })
}

/// A guest opened with `options`, then `event` (`SEED`, `WRITE`, or none) sent to its trait: the opener's entity after it.
fn policed(options: serde_json::Value, event: &str) -> serde_json::Value {
    policed_program(policed_guest(), options, event)
}

fn policed_program(guest: serde_json::Value, mut options: serde_json::Value, event: &str) -> serde_json::Value {
    options["integrations"] = json!("live");
    let kernel = opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] },
        { "from": "idle", "to": "idle", "event": "SEED", "effects": [
            ["program/dispatch", "Notes.Seeder.SEED", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "WRITE", "effects": [
            ["program/dispatch", "Notes.Writer.WRITE", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]));
    let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
    if !event.is_empty() {
        crate::support::door::run(&kernel.program_turn(), "Opener", None, event, Value::Null).unwrap();
    }
    entity(&kernel)
}

fn seed_note_rows() -> serde_json::Value {
    json!({ "rows": [{ "entity": "Note", "rows": [{ "id": "n1", "title": "a row" }] }] })
}

#[test]
fn c44_a_seed_write_is_judged_by_create() {
    let seeded = policed(seed_note_rows(), "");
    assert!(seeded["refused"].to_string().contains("Note"), "{seeded}");
    assert!(seeded["got"]["guest"].as_str().is_none(), "{seeded}");
}

#[test]
fn control_c44_a_seed_write_is_admitted_where_create_names_the_program() {
    let mut program = policed_guest();
    program["orbitals"][0]["entity"]["create_policy"] = json!(["=", "@user.program", true]);
    let seeded = policed_program(program, seed_note_rows(), "");
    assert!(seeded["got"]["guest"].is_string(), "{seeded}");
}

#[test]
fn control_without_a_seed_trait_the_create_policy_refuses_the_same_write() {
    let plain = policed(json!({}), "SEED");
    assert_eq!(plain["got"]["states"]["Seeder"], "refused", "{plain}");
}

#[test]
fn control_another_trait_of_a_guest_is_still_held_to_the_create_policy() {
    let other = policed(json!({}), "WRITE");
    assert_eq!(other["got"]["states"]["Writer"], "refused", "{other}");
}

#[test]
fn edge_a_seed_option_is_refused() {
    for seed in [json!("Seeder"), json!("Nobody"), json!(7)] {
        let written = refused_at_load(json!({ "seed": seed, "integrations": "live" }));
        assert!(written.contains("ORB_LOAD_OPTION_SHAPE") && written.contains("with `seed`"), "{written}");
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", "@payload.options", { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]));
        let carried: Value = from_json_value(&json!({ "program": policed_guest(), "options": { "seed": seed, "integrations": "live" } })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", carried).unwrap();
        let after = entity(&kernel);
        assert!(after["refused"].to_string().contains("seed"), "{after}");
        assert!(after["guest"].as_str().is_none(), "{after}");
    }
}

#[test]
fn a_guest_keeps_its_state_between_dispatches_and_inputs_reads_it() {
    let (kernel, _, _) = opened();
    run(&kernel, "ADD");
    let after = run(&kernel, "READ");
    assert_eq!(
        trait_state(&after["got"], "DiaryList").as_deref(),
        Some("ready"),
        "{after}"
    );
}

#[test]
fn the_mounted_tree_of_a_guest_is_the_page_the_guest_opened_from_its_own_states() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "READ_TREE");
    assert_eq!(after["got"]["page"], "DiaryPage", "{after}");
    let list = &after["got"]["traits"][0];
    assert_eq!(list["trait"], "DiaryList", "{after}");
    assert_eq!(list["instances"][0]["state"], "ready", "the guest's own state, not the opener's: {after}");
    assert_eq!(list["observer"], false, "nothing in the guest asked: {after}");
}

#[test]
fn a_guests_program_is_read_by_its_handle_not_the_openers() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "READ_PROGRAM");
    assert_eq!(after["got"]["name"], guest()["name"], "{after}");
    let orbitals: Vec<&str> = after["got"]["orbitals"].as_array().into_iter().flatten().filter_map(|o| o["name"].as_str()).collect();
    assert_eq!(orbitals, vec!["Diary"], "{after}");
}

#[test]
fn a_second_program_self_of_a_guest_shares_the_first_answer() {
    let (kernel, _, _) = opened();
    let read = || {
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "READ_PROGRAM", Value::Null).unwrap();
        kernel.program_turn().snapshot_trait("Opener", None).entity.get("got").cloned().expect("program/self answered")
    };
    let (first, second) = (read(), read());
    match (&first, &second) {
        (Value::Object(a), Value::Object(b)) => assert!(
            orbital_core_base::value::Shared::ptr_eq(a, b),
            "the second answer is a clone of the first, not a new serialization"
        ),
        other => panic!("program/self answers an object: {other:?}"),
    }
}

#[test]
fn control_the_program_of_an_unknown_guest_is_refused_by_name() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "STRAY_PROGRAM");
    assert!(after["refused"].to_string().contains("no-such-guest"), "{after}");
}

#[test]
fn control_the_mounted_tree_of_an_unknown_guest_is_refused_by_name() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "STRAY_TREE");
    assert!(after["refused"].to_string().contains("no-such-guest"), "{after}");
}

#[test]
fn control_a_dispatch_to_an_unknown_guest_is_refused_by_name() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "STRAY");
    let error = after["refused"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("no-such-guest"), "{after}");
}

#[test]
fn control_a_payload_naming_a_guest_is_not_a_guest_dispatch() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "PAYLOAD_NAMES_GUEST");
    assert!(
        after["got"]["outcomes"].is_null() && after["got"]["states"].is_null(),
        "only the options record names a guest; the payload is the event's own, so the opener's own path answered: {after}"
    );
}

#[test]
fn a_closed_guest_takes_no_more_dispatches() {
    let (kernel, _, _) = opened();
    let closed = run(&kernel, "CLOSE");
    assert!(
        closed.get("refused").is_none_or(serde_json::Value::is_null),
        "closing is answered: {closed}"
    );
    let after = run(&kernel, "ADD");
    assert!(
        after["refused"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("guest")),
        "{after}"
    );
}

#[test]
fn g_cross_729_a_dispatch_to_a_closed_guest_is_refused_with_kind_closed_so_its_host_can_reopen_it() {
    let (kernel, _, _) = opened();
    run(&kernel, "CLOSE");
    let after = run(&kernel, "ADD");
    assert_eq!(after["refused"]["kind"], json!("closed"), "{after}");
}

#[test]
fn control_a_dispatch_to_a_guest_never_opened_is_refused_as_closed_too() {
    let (kernel, _, _) = opened();
    let after = run(&kernel, "STRAY");
    assert_eq!(after["refused"]["kind"], json!("closed"), "{after}");
}

#[test]
fn edge_a_guest_given_grants_needs_the_openers_kernel_spawn_grant() {
    let kernel = opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", { "grants": { "net": {} }, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] }
    ]));
    let after = run(&kernel, "GO");
    assert!(
        after["refused"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("no kernel guest grant covers it")),
        "{after}"
    );
}

fn opening_with_anchored_grants(held: serde_json::Value) -> serde_json::Value {
    let kernel = opener_granted(
        json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "grants": { "anchored": { "exec": [{ "anchor": "exe" }] } }, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]),
        held,
    );
    run(&kernel, "GO")
}

// G-ORBITAL-CORE-156: the grants passed at open take the anchored entries a header declares.
#[test]
fn a_guest_is_passed_the_anchored_exe_grant_its_opener_declares() {
    let after = opening_with_anchored_grants(json!({
        "kernel": [{ "target": "guest", "kinds": ["spawn"] }],
        "anchored": { "exec": [{ "anchor": "exe" }] }
    }));
    assert!(after["refused"].is_null(), "{after}");
    assert!(after["guest"].is_string(), "{after}");
}

#[test]
fn control_a_guest_is_refused_an_anchored_exe_grant_its_opener_does_not_hold() {
    let after = opening_with_anchored_grants(json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }] }));
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("exec") && e.contains("exe")), "{after}");
}

/// What loading a program whose `program/open` carries `options` refuses.
fn refused_at_load(options: serde_json::Value) -> String {
    let transitions = json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] }
    ]);
    opener_loaded(transitions, serde_json::Value::Null, serde_json::Value::Null, KernelConfig::new(crate::support::SCHEDULER))
        .err()
        .expect("the program is refused at load")
}

fn opened_with(options: serde_json::Value) -> serde_json::Value {
    let kernel = opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] }
    ]));
    run(&kernel, "GO")
}

#[test]
fn edge_a_guest_keeping_its_declared_grants_needs_the_openers_kernel_spawn_grant() {
    let after = opened_with(json!({ "declared": true, "integrations": "live" }));
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("no kernel guest grant covers it")), "{after}");
}

#[test]
fn a_guest_opened_with_log_tags_opens() {
    let after = opened_with(json!({ "log": { "app": "tukaj-lej", "release": "releases/41" }, "integrations": "live" }));
    assert!(after.get("refused").is_none_or(|r| r.is_null()), "{after}");
}

#[test]
fn edge_log_is_a_record_of_text() {
    for bad in [json!("tukaj-lej"), json!({ "app": 5 }), json!(["app"])] {
        let after = opened_with(json!({ "log": bad, "integrations": "live" }));
        assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("`log` is a record of text values")), "{after}");
    }
}

#[test]
fn edge_declared_is_a_boolean() {
    let after = opened_with(json!({ "declared": "yes", "integrations": "live" }));
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("`declared` is true or false")), "{after}");
}

#[test]
fn edge_withhold_names_only_listen_or_self_signal() {
    for bad in [json!("listen"), json!(["exec"]), json!([7])] {
        let after = opened_with(json!({ "withhold": bad, "integrations": "live" }));
        assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("`withhold` is a list of \"listen\" and \"self-signal\"")), "{after}");
    }
}

#[test]
fn control_withhold_opens_like_no_options() {
    let after = opened_with(json!({ "withhold": ["listen", "self-signal"], "integrations": "live" }));
    assert!(after["guest"].as_str().is_some_and(|g| g.starts_with("guest-")), "{after}");
}

#[test]
fn control_declared_false_opens_like_no_options() {
    let after = opened_with(json!({ "declared": false, "integrations": "live" }));
    assert!(after["guest"].as_str().is_some_and(|g| g.starts_with("guest-")), "{after}");
}

/// An opener that paints the guest's last screen inside a `guest-view` and turns its control clicks into guest dispatches.
/// A host scopes each guest paint to its painter, so a click reaches the opener as `<Painter>.<EVENT>`.
fn painting_opener() -> Arc<RuntimeKernel> {
    opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "PAINT", "effects": [
            ["set", "@entity.view", ["object/get", ["array/last", "@entity.got.rendered"], "content"]],
            ["render-ui", "main", { "type": "guest-view", "guest": "@entity.guest", "deliver": "GUEST_CONTROL", "paints": "@entity.got.rendered", "children": ["@entity.view"] }]
        ] },
        { "from": "idle", "to": "idle", "event": "GUEST_CONTROL", "effects": [
            ["set", "@entity.clicked", "@payload"],
            ["program/dispatch", "@payload.address", "@payload.payload", { "guest": "@payload.guest", "emit": emit() }]
        ] }
    ]))
}

#[test]
fn a_click_on_a_painted_guest_control_reaches_the_guest_through_the_openers_declared_event() {
    let kernel = painting_opener();
    run(&kernel, "GO");
    run(&kernel, "PAINT");
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "DiaryList.ADD", from_json_value(&json!({ "text": "clicked" })).unwrap()).unwrap();
    let after = entity(&kernel);
    assert_eq!(after["clicked"]["address"], "DiaryList.ADD", "{after}");
    assert_eq!(after["clicked"]["event"], "ADD", "{after}");
    assert_eq!(after["clicked"]["payload"]["text"], "clicked", "{after}");
    assert!(after["clicked"]["guest"].as_str().is_some_and(|g| !g.is_empty()), "{after}");
    assert_eq!(after["got"]["outcomes"][0]["event"], "ADD", "the guest advanced: {after}");
    assert!(painted(&after["got"]).contains(&"A note was added".to_string()), "{after}");
}

#[test]
fn control_a_click_naming_a_trait_the_view_does_not_paint_is_not_delivered() {
    let kernel = painting_opener();
    run(&kernel, "GO");
    run(&kernel, "PAINT");
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "Ghost.ADD", Value::Null).unwrap();
    let after = entity(&kernel);
    assert!(after.get("clicked").is_none_or(serde_json::Value::is_null), "{after}");
}

#[test]
fn control_an_event_naming_no_painter_is_the_openers_own_and_never_a_guest_click() {
    let kernel = painting_opener();
    run(&kernel, "GO");
    run(&kernel, "PAINT");
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "ADD", Value::Null).unwrap();
    let after = entity(&kernel);
    assert!(after.get("clicked").is_none_or(serde_json::Value::is_null), "{after}");
}

#[test]
fn guest_paints_name_the_orbital_of_the_trait_that_drew_them() {
    let (_kernel, _, after) = opened();
    let rendered = after["got"]["rendered"].as_array().expect("paints");
    assert!(!rendered.is_empty() && rendered.iter().all(|p| p["orbital"] == "Diary"), "{after}");
}

#[test]
fn control_before_the_guest_view_is_painted_a_guest_event_is_not_delivered() {
    let kernel = painting_opener();
    run(&kernel, "GO");
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "DiaryList.ADD", Value::Null).unwrap();
    let after = entity(&kernel);
    assert!(after.get("clicked").is_none_or(serde_json::Value::is_null), "{after}");
}

#[test]
fn a_guest_control_naming_its_event_through_a_callback_prop_is_routed_too() {
    let kernel = painting_opener();
    run(&kernel, "GO");
    run(&kernel, "PAINT");
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "DiaryList.PICK_RANGE", from_json_value(&json!({ "value": "1M" })).unwrap()).unwrap();
    let after = entity(&kernel);
    assert_eq!(after["clicked"]["address"], "DiaryList.PICK_RANGE", "{after}");
    assert_eq!(after["clicked"]["payload"]["value"], "1M", "{after}");
}

#[test]
fn a_bare_event_dispatch_reaches_every_guest_trait_that_handles_it_and_answers_its_emits() {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "KEY", "effects": [
            ["program/dispatch", "ADD", { "text": "keyed" }, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "STRAY_KEY", "effects": [
            ["program/dispatch", "NOBODY_HANDLES", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]));
    run(&kernel, "GO");
    let after = run(&kernel, "KEY");
    assert_eq!(after["got"]["outcomes"][0]["trait"], "DiaryList", "{after}");
    assert_eq!(after["got"]["outcomes"][0]["event"], "ADD", "{after}");
    let stray = run(&kernel, "STRAY_KEY");
    assert_eq!(stray["got"]["outcomes"].as_array().map(Vec::len), Some(0), "control: an event no guest trait handles is a no-op: {stray}");
}

/// A browser kernel whose `Stage` delivers a guest control as `GUEST_CONTROL`; `LOCAL` paints its slot itself.
fn browser_stage() -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Playground",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Stage",
                "linkedEntity": "Run",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GUEST_CONTROL", "effects": [["set", "@entity.clicked", "@payload"]] },
                        { "from": "idle", "to": "idle", "event": "LOCAL", "effects": [["render-ui", "main", { "type": "typography", "content": "own paint" }]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()),
        KernelConfig::for_environment(RuntimeEnvironment::Client, crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

/// A server leg's answer in which the server ran `Stage` and painted a guest-view on `main`.
fn server_painted_guest_view() -> orbital_core_runtime::effects::response::EventResponse {
    from_json_value(&json!({
        "success": true,
        "transitioned": true,
        "clientEffectsByTrait": [{
            "traitName": "Stage",
            "effect": ["render-ui", "main", { "type": "stack", "children": [
                { "type": "guest-view", "guest": "guest-7", "deliver": "GUEST_CONTROL", "paints": [{ "slot": "main", "trait": "DiaryList", "orbital": "Diary", "embedded": false, "content": null }], "children": [
                    { "type": "button", "label": "Add", "action": "ADD" }
                ] }
            ] }]
        }]
    }))
    .unwrap()
}

fn stage_entity(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Stage", None).entity).unwrap()
}

#[test]
fn a_guest_view_the_server_painted_for_a_browser_trait_routes_its_clicks() {
    let kernel = browser_stage();
    kernel
        .program_turn().apply_server_response(&server_painted_guest_view(), &std::collections::HashSet::new())
        .unwrap();
    crate::support::door::run(&kernel.program_turn(), "Stage", None, "DiaryList.ADD", from_json_value(&json!({ "text": "x" })).unwrap()).unwrap();
    let after = stage_entity(&kernel);
    assert_eq!(after["clicked"]["guest"], "guest-7", "{after}");
    assert_eq!(after["clicked"]["address"], "DiaryList.ADD", "{after}");
}

#[test]
fn control_once_the_browser_trait_paints_the_slot_itself_the_servers_guest_view_is_gone() {
    let kernel = browser_stage();
    kernel
        .program_turn().apply_server_response(&server_painted_guest_view(), &std::collections::HashSet::new())
        .unwrap();
    crate::support::door::run(&kernel.program_turn(), "Stage", None, "LOCAL", Value::Null).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Stage", None, "DiaryList.ADD", Value::Null).unwrap();
    let after = stage_entity(&kernel);
    assert!(after.get("clicked").is_none_or(serde_json::Value::is_null), "{after}");
}

/// The diary guest whose first screen names the first note it fetched, or "No notes yet" when it fetched none.
fn listing_guest() -> serde_json::Value {
    let mut program = guest();
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][1]["effects"] = json!([
        ["render-ui", "main", { "type": "typography", "content":
            ["if", ["=", ["array/len", "@payload.data"], 0], "No notes yet", ["object/get", ["array/nth", "@payload.data", 0], "text"]] }]
    ]);
    program
}

fn open_with_rows(rows: serde_json::Value) -> serde_json::Value {
    open_program_with_rows(listing_guest(), rows)
}

fn open_program_with_rows(program: serde_json::Value, rows: serde_json::Value) -> serde_json::Value {
    let kernel = opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", { "rows": "@payload.rows", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] }
    ]));
    let payload = from_json_value(&json!({ "program": program, "rows": rows })).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).unwrap();
    entity(&kernel)
}

fn seeded_under_create_rule(rule: serde_json::Value) -> serde_json::Value {
    let mut program = listing_guest();
    program["orbitals"][0]["entity"]["create_policy"] = rule;
    open_program_with_rows(program, json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": "Seeded note" }] }]))
}

#[test]
fn c65_a_row_the_create_rule_refuses_is_not_seeded_by_open() {
    let after = seeded_under_create_rule(json!(false));
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("@Create denied")), "{after}");
    assert!(after.get("guest").is_none_or(serde_json::Value::is_null), "{after}");
}

#[test]
fn control_c65_a_create_rule_naming_the_program_admits_seeded_rows() {
    let after = seeded_under_create_rule(json!(["=", "@user.program", true]));
    assert!(painted(&after["got"]).contains(&"Seeded note".to_string()), "{after}");
}

#[test]
fn g65_an_open_naming_no_integrations_is_refused() {
    let after = opened_with(json!({}));
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("`integrations`")), "{after}");
}

#[test]
fn control_g65_live_and_mock_opens_open_as_named() {
    for word in ["live", "mock"] {
        let after = opened_with(json!({ "integrations": word }));
        assert!(after["guest"].is_string(), "{word}: {after}");
    }
}

#[test]
fn c65_a_client_role_open_naming_no_client_id_is_refused() {
    let after = opened_with(json!({ "role": "client", "mount": false }));
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("`clientId`")), "{after}");
}

#[test]
fn control_c65_a_client_role_open_naming_its_client_id_opens() {
    let after = opened_with(json!({ "role": "client", "mount": false, "clientId": "tab" }));
    assert!(after["guest"].is_string(), "{after}");
}

fn client_role_emit_under_read(read: serde_json::Value) -> serde_json::Value {
    let program = json!({
        "name": "Shelf",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shelf",
            "entity": { "name": "Slip", "persistence": "runtime", "read_policy": read,
                        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{
                "name": "Shelver",
                "linkedEntity": "Slip",
                "dispatch": "client",
                "emits": [{ "event": "SHOWN", "payloadSchema": [{ "name": "one", "type": "object", "entity": "Slip" }] }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SHOW", "effects": [
                        ["emit", "SHOWN", { "one": { "id": "s1", "title": "held" } }],
                        ["render-ui", "main", { "type": "typography", "content": "shown" }]
                    ] }]
                }
            }],
            "pages": [{ "name": "ShelfPage", "path": "/shelf", "traits": [{ "ref": "Shelver" }] }]
        }]
    });
    let kernel = opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", { "role": "client", "mount": false, "clientId": "tab" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] },
        { "from": "idle", "to": "idle", "event": "SHOW", "effects": [
            ["program/dispatch", "Shelver.SHOW", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]));
    let payload = from_json_value(&json!({ "program": program })).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).unwrap();
    run(&kernel, "SHOW")
}

#[test]
fn c48_a_client_role_guest_answer_loses_refused_rows() {
    let after = client_role_emit_under_read(json!(["=", "@user.role", "manager"]));
    let shown = &after["got"]["emitted"][0];
    assert_eq!(shown["event"], "SHOWN", "{after}");
    assert!(shown["payload"].get("one").is_none_or(serde_json::Value::is_null), "{after}");
}

#[test]
fn control_c48_readable_rows_stay() {
    let after = client_role_emit_under_read(json!(true));
    let shown = &after["got"]["emitted"][0];
    assert_eq!(shown["event"], "SHOWN", "{after}");
    assert_eq!(shown["payload"]["one"]["id"], "s1", "{after}");
}

#[test]
fn rows_given_to_open_are_in_the_guests_store_before_its_page_mounts() {
    let after = open_with_rows(json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": "Seeded note" }] }]));
    assert!(
        painted(&after["got"]).contains(&"Seeded note".to_string()),
        "the guest's INIT fetch answered the seeded row: {after}"
    );
}

#[test]
fn control_a_guest_opened_without_rows_starts_with_an_empty_store() {
    let after = open_with_rows(json!([]));
    assert!(painted(&after["got"]).contains(&"No notes yet".to_string()), "{after}");
}

#[test]
fn edge_rows_that_do_not_fit_or_name_an_undeclared_entity_refuse_the_open() {
    let misfit = open_with_rows(json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": 7 }] }]));
    assert!(
        misfit["refused"]["error"].as_str().is_some_and(|e| e.contains("DiaryNote")),
        "a row that breaks its entity's declaration is refused, naming it: {misfit}"
    );
    let stranger = open_with_rows(json!([{ "entity": "Ghost", "rows": [{ "id": "g1" }] }]));
    assert!(
        stranger["refused"]["error"].as_str().is_some_and(|e| e.contains("Ghost")),
        "rows for an entity the program does not declare are refused: {stranger}"
    );
    assert!(misfit["guest"].as_str().unwrap_or_default().is_empty(), "a refused open opens no guest: {misfit}");
}

/// The listing diary with its notes bound to a `Rows` driver orbital that answers no row verb, by the app default or
/// the entity's own binding.
fn store_bound_guest(entity_level: bool) -> serde_json::Value {
    let mut program = listing_guest();
    if entity_level {
        program["orbitals"][0]["entity"]["store"] = json!("Rows");
    } else {
        program["store"] = json!("Rows");
    }
    program["orbitals"].as_array_mut().unwrap().push(json!({
        "name": "Rows",
        "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
    }));
    program
}

fn open_store_bound(options: serde_json::Value, entity_level: bool) -> serde_json::Value {
    let kernel = opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] }
    ]));
    let rows = json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": "Seeded note" }] }]);
    let payload = from_json_value(&json!({ "program": store_bound_guest(entity_level), "rows": rows })).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).unwrap();
    entity(&kernel)
}

#[test]
fn a_guest_opened_with_mocked_integrations_answers_its_store_bound_rows_from_its_own_store() {
    for entity_level in [false, true] {
        let after = open_store_bound(json!({ "rows": "@payload.rows", "integrations": "mock" }), entity_level);
        assert!(
            painted(&after["got"]).contains(&"Seeded note".to_string()),
            "entity-level binding {entity_level}: the mocked guest's fetch answered its own seeded row: {after}"
        );
    }
}

#[test]
fn control_a_live_guest_keeps_its_store_driver() {
    for options in [json!({ "rows": "@payload.rows", "integrations": "live" })] {
        let after = open_store_bound(options.clone(), false);
        assert!(
            !painted(&after["got"]).contains(&"Seeded note".to_string()),
            "{options}: a live guest's notes are its driver's, never read from its own store: {after}"
        );
    }
}

#[test]
fn edge_an_integrations_word_that_is_not_live_or_mock_is_refused_when_the_program_loads() {
    let refusal = refused_at_load(json!({ "integrations": "fake" }));
    assert!(refusal.contains("ORB_LOAD_OPTION_SHAPE") && refusal.contains("integrations"), "{refusal}");
}

#[test]
fn edge_an_integrations_value_that_is_not_a_word_is_refused_when_opened() {
    let after = opened_with(json!({ "integrations": true }));
    assert!(
        after["refused"]["error"].as_str().is_some_and(|e| e.contains("`integrations` is \"live\" or \"mock\"")),
        "{after}"
    );
}

/// `Catalog` embeds `Gate` in its render; `Gate` embeds `Button` through a config prop, as a role gate does. `Dialog`
/// listens for `CREATE` from `Catalog`, `Bystander` for `CREATE` from a trait the button is not inside.
fn nested_control_guest() -> serde_json::Value {
    let state = |name: &str, effects: serde_json::Value| json!({ "name": name, "linkedEntity": "Row", "stateMachine": {
        "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }]
    } });
    let mut gate = state("Gate", json!([["render-ui", "main", { "type": "box", "children": ["@config.content"] }]]));
    gate["config"] = json!({ "content": { "type": "unknown", "default": "@trait.Button" } });
    let listening = |name: &str, source: &str| json!({
        "name": name, "linkedEntity": "Row",
        "listens": [{ "event": "CREATE", "triggers": "OPEN", "source": { "kind": "trait", "trait": source } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "INIT" },
            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["render-ui", "modal", { "type": "typography", "content": format!("{name} opened") }]] }
        ] }
    });
    json!({
        "name": "Nested", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Nested",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                state("Catalog", json!([["render-ui", "main", { "type": "box", "children": ["@trait.Gate"] }]])),
                gate,
                state("Button", json!([["render-ui", "main", { "type": "button", "action": "CREATE" }]])),
                listening("Dialog", "Catalog"),
                listening("Bystander", "Elsewhere"),
                state("Elsewhere", json!([]))
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Catalog" }, { "ref": "Dialog" }, { "ref": "Bystander" }, { "ref": "Elsewhere" }] }]
        }]
    })
}

fn click_nested(address: &str) -> serde_json::Value {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "CLICK", "effects": [
            ["program/dispatch", address, {}, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]));
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": nested_control_guest() })).unwrap()).unwrap();
    assert!(entity(&kernel)["guest"].as_str().is_some(), "{}", entity(&kernel));
    run(&kernel, "CLICK")
}

#[test]
fn a_click_inside_a_control_embedded_through_config_bubbles_to_the_trait_a_listener_names() {
    let after = click_nested("Button.CREATE");
    assert!(painted(&after["got"]).contains(&"Dialog opened".to_string()), "{after}");
}

#[test]
fn control_a_click_never_reaches_a_listener_of_a_trait_the_control_is_not_inside() {
    let after = click_nested("Button.CREATE");
    assert!(!painted(&after["got"]).contains(&"Bystander opened".to_string()), "{after}");
}

/// A kernel whose `GO` opens the diary guest and `READ_GUEST` reads it, with the guest handle kept per session by the test.
fn session_opener() -> Arc<RuntimeKernel> {
    opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "READ_GUEST", "effects": [
            ["program/inputs", { "guest": "@payload.guest", "state": "Diary" }, { "emit": emit() }]
        ] }
    ]))
}

fn open_in_session(kernel: &RuntimeKernel, session: &str) -> String {
    let turn = kernel.host_turn(Some(session));
    let payload = from_json_value(&json!({ "program": guest() })).unwrap();
    crate::support::door::run(&turn, "Opener", None, "GO", payload).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Opener", None).entity).unwrap()["guest"].as_str().unwrap().to_string()
}

fn read_guest(kernel: &RuntimeKernel, session: &str, handle: &str) -> serde_json::Value {
    let turn = kernel.host_turn(Some(session));
    crate::support::door::run(&turn, "Opener", None, "READ_GUEST", from_json_value(&json!({ "guest": handle })).unwrap()).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Opener", None).entity).unwrap()
}

#[test]
fn a_guest_ends_with_the_session_that_opened_it() {
    let kernel = session_opener();
    let handle = open_in_session(&kernel, "tab-a");
    kernel.free_session("tab-a");
    kernel.revive_session("tab-a");
    let after = read_guest(&kernel, "tab-a", &handle);
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains(&handle)), "{after}");
}

#[test]
fn control_ending_one_session_leaves_another_sessions_guest_open() {
    let kernel = session_opener();
    let kept = open_in_session(&kernel, "tab-b");
    open_in_session(&kernel, "tab-a");
    kernel.free_session("tab-a");
    let after = read_guest(&kernel, "tab-b", &kept);
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
}

struct AlwaysPending;
impl orbital_core_runtime::kernel::SessionPending for AlwaysPending {
    fn pending(&self, _session: &str) -> bool {
        true
    }
}

#[test]
fn a_guests_ticks_stop_once_the_tab_that_opened_it_is_gone() {
    let kernel = session_opener();
    kernel.set_session_pending(Arc::new(AlwaysPending));
    let stream = kernel.open_session_stream("tab-a");
    let handle = open_in_session(&kernel, "tab-a");
    drop(stream);
    assert!(matches!(kernel.guest_live_pass(&handle), Ok(orbital_core_runtime::kernel::GuestTicks::Closed)));
}

#[test]
fn control_a_guests_ticks_continue_while_its_tab_is_connected() {
    let kernel = session_opener();
    kernel.set_session_pending(Arc::new(AlwaysPending));
    let _stream = kernel.open_session_stream("tab-a");
    let handle = open_in_session(&kernel, "tab-a");
    assert!(!matches!(kernel.guest_live_pass(&handle), Ok(orbital_core_runtime::kernel::GuestTicks::Closed)));
}

struct GuestWork(std::sync::atomic::AtomicBool);
impl orbital_core_runtime::kernel::SessionPending for GuestWork {
    fn pending(&self, _session: &str) -> bool {
        false
    }
    fn work_in_flight(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn closed_tab_with_guest_work(busy: bool) -> (Arc<RuntimeKernel>, String, Arc<GuestWork>) {
    let kernel = session_opener();
    let stream = kernel.open_session_stream("tab-a");
    let handle = open_in_session(&kernel, "tab-a");
    let work = Arc::new(GuestWork(std::sync::atomic::AtomicBool::new(busy)));
    kernel.guest_kernel(&handle).unwrap().set_session_pending(work.clone());
    drop(stream);
    kernel.settle_host_work();
    (kernel, handle, work)
}

#[test]
fn a_closed_tabs_session_outlives_its_guests_call_in_flight_and_ends_after_it() {
    let (kernel, handle, work) = closed_tab_with_guest_work(true);
    assert!(kernel.guest_kernel(&handle).is_some(), "the guest's call in flight is the tab's own work (EXEC-DIST-9)");
    work.0.store(false, std::sync::atomic::Ordering::SeqCst);
    kernel.free_quiet_sessions();
    assert!(kernel.guest_kernel(&handle).is_none());
}

#[test]
fn control_a_closed_tabs_guest_with_no_call_in_flight_ends_with_it() {
    let (kernel, handle, _work) = closed_tab_with_guest_work(false);
    assert!(kernel.guest_kernel(&handle).is_none());
}

fn paints(name: &str, content: &str) -> serde_json::Value {
    json!({
        "name": name,
        "linkedEntity": "ShopItem",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                ["render-ui", "main", { "type": "typography", "content": content }]
            ] }]
        }
    })
}

fn lists(name: &str) -> serde_json::Value {
    json!({
        "name": name,
        "linkedEntity": "ShopItem",
        "stateMachine": {
            "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
            "transitions": [
                { "from": "loading", "to": "loading", "event": "INIT", "effects": [
                    ["fetch", "ShopItem", { "emit": { "success": "LOADED", "failure": "FAILED" } }]
                ] },
                { "from": "loading", "to": "ready", "event": "LOADED", "effects": [
                    ["render-ui", "main", { "type": "typography", "content":
                        ["if", ["=", ["array/len", "@payload.data"], 0], "none listed", ["object/get", ["array/nth", "@payload.data", 0], "name"]] }]
                ] },
                { "from": "loading", "to": "loading", "event": "FAILED", "effects": [] }
            ]
        }
    })
}

fn shop_orbital(name: &str, entity: &str, traits: serde_json::Value, pages: serde_json::Value) -> serde_json::Value {
    json!({
        "name": name,
        "entity": { "name": entity, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": entity.to_lowercase(), "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
        "traits": traits,
        "pages": pages
    })
}

fn shop() -> serde_json::Value {
    json!({
        "name": "Shop",
        "typeContractVersion": 1,
        "orbitals": [shop_orbital("Main", "ShopItem",
            json!([paints("Booter", "boot ran"), paints("HomeT", "home ran"), lists("ListT"), paints("OtherT", "other ran")]),
            json!([
                { "name": "Home", "path": "/", "traits": [{ "ref": "HomeT" }] },
                { "name": "List", "path": "/list", "traits": [{ "ref": "ListT" }] },
                { "name": "Other", "path": "/other", "traits": [{ "ref": "OtherT" }] },
                { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Booter" }] }
            ]))]
    })
}

fn late_orbital_ref() -> &'static str {
    "lazy/Late.orb"
}

fn shop_with_lazy_page() -> serde_json::Value {
    let mut program = shop();
    program["lazyPages"] = json!([{
        "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": late_orbital_ref(),
        "traits": [{ "name": "LateT", "dispatchMode": "persistedAwaited", "embeds": [] }]
    }]);
    program["lazyPrograms"] = json!({
        late_orbital_ref(): {
            "name": "Late",
            "typeContractVersion": 1,
            "orbitals": [shop_orbital("Late", "LateItem",
                json!([{
                    "name": "LateT", "linkedEntity": "LateItem",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                            ["render-ui", "main", { "type": "typography", "content": "late ran" }]
                        ] }]
                    }
                }]),
                json!([{ "name": "LatePage", "path": "/late", "traits": [{ "ref": "LateT" }] }]))]
        }
    });
    program
}

fn shop_opener() -> Arc<RuntimeKernel> {
    opener(shop_opener_transitions())
}

fn shop_opener_transitions() -> serde_json::Value {
    json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", "@payload.options", { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] },
        { "from": "idle", "to": "idle", "event": "NAV", "effects": [
            ["program/navigate", { "guest": "@entity.guest", "route": "@payload.route", "rows": "@payload.rows" }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "STEP", "effects": [
            ["program/dispatch", "@payload.address", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "REMOUNT", "effects": [
            ["program/navigate", { "guest": "@entity.guest", "route": "@payload.route", "rows": "@payload.rows", "remount": true }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "NAV_CRUMB", "effects": [
            ["program/navigate", { "guest": "@entity.guest", "route": "@payload.route", "rows": "@payload.rows", "crumb": "@payload.crumb" }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "NAV_SEEDS", "effects": [
            ["program/navigate", { "guest": "@entity.guest", "route": "@payload.route", "mount": false }, { "emit": emit() }]
        ] }
    ])
}

fn shop_event(kernel: &RuntimeKernel, event: &str, payload: serde_json::Value) -> serde_json::Value {
    crate::support::door::run(&kernel.program_turn(), "Opener", None, event, from_json_value(&payload).unwrap()).unwrap();
    entity(kernel)
}

fn open_shop(program: serde_json::Value, options: serde_json::Value) -> (Arc<RuntimeKernel>, serde_json::Value) {
    let kernel = shop_opener();
    let mut options = options;
    options["integrations"] = json!("live");
    let after = shop_event(&kernel, "GO", json!({ "program": program, "options": options }));
    (kernel, after)
}

fn mounted(answer: &serde_json::Value) -> Vec<String> {
    let mut names: Vec<String> = answer["states"].as_object().into_iter().flatten().map(|(name, _)| name.clone()).collect();
    names.sort();
    names
}

#[test]
fn open_mounts_the_boot_traits_and_the_default_routed_page_and_no_other_page() {
    let (_, after) = open_shop(shop(), json!({}));
    assert_eq!(mounted(&after["got"]), ["Booter", "HomeT"], "boot trait and the first route page mount: {after}");
    let texts = painted(&after["got"]);
    assert!(texts.contains(&"boot ran".to_string()) && texts.contains(&"home ran".to_string()), "{after}");
    assert!(!texts.contains(&"other ran".to_string()), "a trait only on another page is not mounted: {after}");
}

#[test]
fn open_with_a_route_mounts_that_page_and_the_boot_traits() {
    let (_, after) = open_shop(shop(), json!({ "route": "/other" }));
    assert_eq!(mounted(&after["got"]), ["Booter", "OtherT"], "{after}");
    assert!(
        !painted(&after["got"]).contains(&"home ran".to_string()),
        "control: the default page is not mounted when a route is named: {after}"
    );
}

#[test]
fn navigate_mounts_the_new_route_after_seeding_its_rows() {
    let (kernel, _) = open_shop(shop(), json!({}));
    let after = shop_event(
        &kernel,
        "NAV",
        json!({ "route": "/list", "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "Seeded item" }] }] }),
    );
    assert_eq!(mounted(&after["got"]), ["ListT"], "only the new route's trait mounts: {after}");
    assert!(painted(&after["got"]).contains(&"Seeded item".to_string()), "the INIT fetch saw the seeded row: {after}");
}

#[test]
fn navigate_with_mount_false_runs_nothing_and_answers_the_routes_seeds() {
    let (kernel, _) = open_shop(shop(), json!({}));
    let after = shop_event(&kernel, "NAV_SEEDS", json!({ "route": "/list" }));
    assert_eq!(after["got"]["seeds"], json!([{ "trait": "ListT", "event": "INIT" }]), "{after}");
    assert_eq!(after["got"]["outcomes"], json!([]), "no seed ran: {after}");
    assert!(!painted(&after["got"]).contains(&"none listed".to_string()), "{after}");
}

#[test]
fn control_navigate_without_rows_fetches_an_empty_store() {
    let (kernel, _) = open_shop(shop(), json!({}));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    assert!(painted(&after["got"]).contains(&"none listed".to_string()), "{after}");
}

fn page(answer: &serde_json::Value) -> Vec<String> {
    answer["page"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect()
}

#[test]
fn open_and_navigate_answer_the_routed_page_traits_and_a_revisit_still_names_its_page() {
    let (kernel, opened) = open_shop(shop(), json!({}));
    assert_eq!(page(&opened["got"]), ["HomeT"], "the open names the routed page, not the boot traits: {opened}");
    let listed = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    assert_eq!(page(&listed["got"]), ["ListT"], "{listed}");
    let home = shop_event(&kernel, "NAV", json!({ "route": "/", "rows": [] }));
    assert!(mounted(&home["got"]).is_empty(), "nothing new mounts on a revisit: {home}");
    assert_eq!(page(&home["got"]), ["HomeT"], "a revisit still names the page it shows: {home}");
    assert_eq!(opened["got"]["route"], "/", "the open answers the route it resolved: {opened}");
    assert_eq!(listed["got"]["route"], "/list", "{listed}");
    assert_eq!(home["got"]["route"], "/", "{home}");
}

#[test]
fn navigating_to_a_mounted_route_mounts_nothing_new() {
    let (kernel, _) = open_shop(shop(), json!({}));
    shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    let again = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    assert!(mounted(&again["got"]).is_empty(), "{again}");
    assert!(again["got"]["outcomes"].as_array().is_some_and(Vec::is_empty), "{again}");
    let home = shop_event(&kernel, "NAV", json!({ "route": "/", "rows": [] }));
    assert!(mounted(&home["got"]).is_empty(), "control: the route open at start is already mounted: {home}");
}

#[test]
fn a_remount_runs_every_trait_of_the_mounted_page_again() {
    let (kernel, _) = open_shop(shop(), json!({}));
    let again = shop_event(&kernel, "REMOUNT", json!({ "route": "/", "rows": [] }));
    assert_eq!(mounted(&again["got"]), ["HomeT"], "the page's trait runs again although it is mounted: {again}");
    assert!(painted(&again["got"]).contains(&"home ran".to_string()), "{again}");
    assert!(!painted(&again["got"]).contains(&"boot ran".to_string()), "control: a boot trait is not part of the page and does not run again: {again}");
}

#[test]
fn a_remounted_page_reads_the_rows_written_since_it_first_mounted() {
    let (kernel, _) = open_shop(shop(), json!({}));
    let first = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    assert!(painted(&first["got"]).contains(&"none listed".to_string()), "{first}");
    let again = shop_event(
        &kernel,
        "REMOUNT",
        json!({ "route": "/list", "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "Seeded later" }] }] }),
    );
    assert!(painted(&again["got"]).contains(&"Seeded later".to_string()), "the re-run INIT fetch saw the new row: {again}");
}

#[test]
fn edge_navigate_refuses_an_unknown_guest_and_rows_for_an_undeclared_entity() {
    let (kernel, _) = open_shop(shop(), json!({}));
    let ghost = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [{ "entity": "Ghost", "rows": [] }] }));
    assert!(ghost["refused"]["error"].as_str().is_some_and(|e| e.contains("program/navigate") && e.contains("Ghost")), "{ghost}");
    let stray = shop_opener();
    let none = shop_event(&stray, "NAV", json!({ "route": "/list", "rows": [] }));
    assert!(none["refused"]["error"].as_str().is_some_and(|e| e.contains("program/navigate")), "{none}");
}

#[test]
fn control_an_unknown_top_level_key_refuses_the_open_naming_it_while_the_lazy_carrier_does_not() {
    let mut program = shop_with_lazy_page();
    program["strayKey"] = json!(1);
    let (_, refused) = open_shop(program, json!({}));
    assert!(refused["refused"]["error"].as_str().is_some_and(|e| e.contains("strayKey")), "{refused}");
}

#[test]
fn a_lazy_page_in_the_value_loads_only_when_navigated_to() {
    let (kernel, opened) = open_shop(shop_with_lazy_page(), json!({}));
    assert!(opened.get("refused").is_none_or(serde_json::Value::is_null), "{opened}");
    assert_eq!(mounted(&opened["got"]), ["Booter", "HomeT"], "the lazy page is not loaded by the open: {opened}");
    let after = shop_event(&kernel, "NAV", json!({ "route": "/late", "rows": [] }));
    assert_eq!(mounted(&after["got"]), ["LateT"], "{after}");
    assert!(painted(&after["got"]).contains(&"late ran".to_string()), "{after}");
}

#[test]
fn control_a_lazy_page_the_value_does_not_carry_refuses_the_navigate_naming_its_file() {
    let mut program = shop_with_lazy_page();
    program["lazyPrograms"] = json!({});
    let (kernel, opened) = open_shop(program, json!({}));
    assert!(opened.get("refused").is_none_or(serde_json::Value::is_null), "{opened}");
    let after = shop_event(&kernel, "NAV", json!({ "route": "/late", "rows": [] }));
    assert!(
        after["refused"]["error"].as_str().is_some_and(|e| e.contains("Late")),
        "a lazy page with no carried program is refused, not read from disk: {after}"
    );
}

/// `shop()` with a boot trait that hears each route mount's `$MOUNT` and stores a row named after the page.
fn shop_with_mount_seeder(listens: bool) -> serde_json::Value {
    let mut program = shop();
    let mut seeder = json!({
        "name": "Seeder",
        "linkedEntity": "ShopItem",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "SEED", "name": "SEED", "payloadSchema": [
                { "name": "page", "type": "string", "required": true },
                { "name": "route", "type": "string", "required": true },
                { "name": "traits", "type": "array", "items": { "type": "string" }, "required": true },
                { "name": "entities", "type": "array", "items": { "type": "string" }, "required": true }
            ] }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                { "from": "idle", "to": "idle", "event": "SEED", "effects": [
                    ["persist", "create", "ShopItem", { "name": ["str/concat", "@payload.page", " ", ["str/join", "@payload.entities", ","]] }]
                ] }
            ]
        }
    });
    if listens {
        seeder["listens"] = json!([{ "event": "$MOUNT", "triggers": "SEED" }]);
    }
    program["orbitals"][0]["traits"].as_array_mut().unwrap().push(seeder);
    program["orbitals"][0]["pages"].as_array_mut().unwrap().iter_mut()
        .find(|p| p["name"] == "Bg").unwrap()["traits"].as_array_mut().unwrap().push(json!({ "ref": "Seeder" }));
    program
}

/// `shop()` with a boot orbital whose runtime-singleton trait keeps the route its `$MOUNT` heard and answers `ASK` with it.
fn shop_with_remembering_seeder() -> serde_json::Value {
    let mut program = shop();
    program["orbitals"].as_array_mut().unwrap().push(json!({
        "name": "Seed",
        "entity": { "name": "SeedState", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" }, { "name": "heard", "type": "string", "default": "" }
        ] },
        "traits": [{
            "name": "Seeder",
            "linkedEntity": "SeedState",
            "listens": [{ "event": "$MOUNT", "triggers": "SEED" }],
            "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }],
                "events": [
                    { "key": "SEED", "name": "SEED", "payloadSchema": [{ "name": "route", "type": "string", "required": true }] },
                    { "key": "SAID", "name": "SAID", "payloadSchema": [{ "name": "heard", "type": "string", "required": true }] }
                ],
                "transitions": [
                    { "from": "ready", "to": "ready", "event": "INIT", "effects": [] },
                    { "from": "ready", "to": "ready", "event": "SEED", "effects": [["set", "@entity.heard", "@payload.route"]] },
                    { "from": "ready", "to": "ready", "event": "ASK", "effects": [["emit", "SAID", { "heard": "@entity.heard" }]] }
                ]
            }
        }],
        "pages": [{ "name": "SeedBg", "path": "", "protocol": "boot", "traits": [{ "ref": "Seeder" }] }]
    }));
    program
}

#[test]
fn a_boot_singleton_keeps_what_its_mount_listener_set_for_the_guests_next_dispatch() {
    let (kernel, after) = open_shop(shop_with_remembering_seeder(), json!({ "route": "/list" }));
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    let asked = shop_event(&kernel, "STEP", json!({ "address": "Seed.Seeder.ASK" }));
    let said = asked["got"]["emitted"].as_array().into_iter().flatten().find(|e| e["event"] == "SAID").cloned();
    assert_eq!(
        said.as_ref().map(|e| e["payload"]["heard"].clone()),
        Some(json!("/list")),
        "the open's mount INITs the boot trait before or without dropping the instance its $MOUNT listener wrote (EXEC-SEED-2/7): {asked}"
    );
}

#[test]
fn control_a_boot_singleton_never_mounted_by_a_route_answers_its_default() {
    let (kernel, _) = open_shop(shop_with_remembering_seeder(), json!({}));
    let asked = shop_event(&kernel, "STEP", json!({ "address": "Seed.Seeder.ASK" }));
    let said = asked["got"]["emitted"].as_array().into_iter().flatten().find(|e| e["event"] == "SAID").cloned();
    assert_eq!(said.map(|e| e["payload"]["heard"].clone()), Some(json!("/")), "the default route's mount was heard: {asked}");
}

#[test]
fn a_guest_route_open_announces_mount_before_the_page_mounts() {
    let (_, after) = open_shop(shop_with_mount_seeder(true), json!({ "route": "/list" }));
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(
        painted(&after["got"]).contains(&"List ShopItem".to_string()),
        "the $MOUNT listener stored its row before ListT's INIT fetch, with the page and its entities: {after}"
    );
}

#[test]
fn a_guest_runs_a_mount_listener_that_is_also_a_page_seed_before_any_seed_lifecycle() {
    let mut program = shop_with_mount_seeder(true);
    let pages = program["orbitals"][0]["pages"].as_array_mut().unwrap();
    pages.iter_mut().find(|p| p["name"] == "Bg").unwrap()["traits"].as_array_mut().unwrap().retain(|t| t["ref"] != "Seeder");
    pages.iter_mut().find(|p| p["name"] == "List").unwrap()["traits"] = json!([{ "ref": "ListT" }, { "ref": "Seeder" }]);
    let (_, after) = open_shop(program, json!({ "route": "/list" }));
    assert!(
        painted(&after["got"]).contains(&"List ShopItem".to_string()),
        "the Seeder's $MOUNT delivery is not held for its own INIT (EXEC-SEED-7 precedes EXEC-SEED-2): {after}"
    );
}

#[test]
fn control_a_guest_without_a_mount_listener_mounts_its_page_on_an_empty_store() {
    let (_, after) = open_shop(shop_with_mount_seeder(false), json!({ "route": "/list" }));
    assert!(painted(&after["got"]).contains(&"none listed".to_string()), "{after}");
}

/// `shop()` with a boot trait that hears each route mount's `$MOUNT` and stores a row only when the navigate's crumb is "Seven".
fn shop_with_crumb_seeder() -> serde_json::Value {
    let mut program = shop();
    let seeder = json!({
        "name": "Seeder",
        "linkedEntity": "ShopItem",
        "listens": [{ "event": "$MOUNT", "triggers": "SEED" }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "SEED", "name": "SEED", "payloadSchema": [
                { "name": "route", "type": "string", "required": true },
                { "name": "crumb", "type": "string" }
            ] }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                { "from": "idle", "to": "idle", "event": "SEED", "guard": ["=", "@payload.crumb", "Seven"], "effects": [
                    ["persist", "create", "ShopItem", { "name": "crumb Seven" }]
                ] }
            ]
        }
    });
    program["orbitals"][0]["traits"].as_array_mut().unwrap().push(seeder);
    program["orbitals"][0]["pages"].as_array_mut().unwrap().iter_mut()
        .find(|p| p["name"] == "Bg").unwrap()["traits"].as_array_mut().unwrap().push(json!({ "ref": "Seeder" }));
    program
}

#[test]
fn a_guest_navigate_carries_its_crumb_into_the_route_mount() {
    let (kernel, _) = open_shop(shop_with_crumb_seeder(), json!({ "route": "/other" }));
    let after = shop_event(&kernel, "NAV_CRUMB", json!({ "route": "/list", "rows": [], "crumb": "Seven" }));
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(painted(&after["got"]).contains(&"crumb Seven".to_string()), "the $MOUNT listener heard the navigate's crumb before ListT's INIT fetch: {after}");
}

#[test]
fn control_a_guest_navigate_without_a_crumb_delivers_none() {
    let (kernel, _) = open_shop(shop_with_crumb_seeder(), json!({ "route": "/other" }));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(painted(&after["got"]).contains(&"none listed".to_string()), "no crumb, no crumb row: {after}");
}

#[test]
fn a_guest_navigate_announces_mount_for_the_new_route_before_mounting_it() {
    let (kernel, _) = open_shop(shop_with_mount_seeder(true), json!({ "route": "/other" }));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    let texts = painted(&after["got"]);
    assert!(texts.contains(&"Other ShopItem".to_string()), "the open's own route was announced first: {after}");
}

#[test]
fn edge_an_open_naming_no_route_announces_the_page_it_resolves_to() {
    let (kernel, _) = open_shop(shop_with_mount_seeder(true), json!({}));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }));
    assert!(painted(&after["got"]).contains(&"Home ShopItem".to_string()), "{after}");
}

/// A page that lists both its layout trait and the trait the layout embeds (`@trait.Child`), as an inlined organism does.
fn shop_with_listed_embed() -> serde_json::Value {
    let mut program = shop();
    let traits = program["orbitals"][0]["traits"].as_array_mut().unwrap();
    traits.push(json!({
        "name": "Shell",
        "linkedEntity": "ShopItem",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                ["render-ui", "main", { "type": "stack", "children": ["@trait.Child"] }]
            ] }]
        }
    }));
    traits.push(paints("Child", "child ran"));
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(
        json!({ "name": "Portal", "path": "/portal", "traits": [{ "ref": "Child" }, { "ref": "Shell" }] }),
    );
    program
}

fn embedded_flag(answer: &serde_json::Value, trait_name: &str) -> Option<bool> {
    answer["rendered"].as_array()?.iter().find(|p| p["trait"] == trait_name).and_then(|p| p["embedded"].as_bool())
}

#[test]
fn a_trait_the_page_lists_and_another_trait_embeds_paints_as_embedded() {
    let (_, after) = open_shop(shop_with_listed_embed(), json!({ "route": "/portal" }));
    assert_eq!(embedded_flag(&after["got"], "Child"), Some(true), "Shell embeds Child, so Child is not a page root: {after}");
    assert_eq!(embedded_flag(&after["got"], "Shell"), Some(false), "control: the layout nobody embeds is the page root: {after}");
}

#[test]
fn edge_navigating_to_a_page_with_a_listed_embed_marks_it_embedded_too() {
    let (kernel, _) = open_shop(shop_with_listed_embed(), json!({}));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/portal", "rows": [] }));
    assert_eq!(embedded_flag(&after["got"], "Child"), Some(true), "{after}");
    assert_eq!(embedded_flag(&after["got"], "Shell"), Some(false), "{after}");
}

fn translated_guest(messages: bool) -> serde_json::Value {
    let mut program = json!({
        "name": "Greeter",
        "typeContractVersion": 1,
        "locales": ["en", "ar"],
        "orbitals": [{
            "name": "Greeter",
            "entity": { "name": "Greeting", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Greet",
                "linkedEntity": "Greeting",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                        ["render-ui", "main", { "type": "typography", "content": ["i18n/t", "greeter:hello"] }]
                    ] }]
                }
            }],
            "pages": [{ "name": "GreetPage", "path": "/", "traits": [{ "ref": "Greet" }] }]
        }]
    });
    if messages {
        program["messages"] = json!({ "en": { "greeter:hello": "Hello" }, "ar": { "greeter:hello": "مرحبا" } });
    }
    program
}

fn open_value(program: serde_json::Value) -> serde_json::Value {
    let kernel = opener(json!([open_transition()]));
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": program })).unwrap())
        .unwrap();
    entity(&kernel)
}

#[test]
fn a_guest_paints_the_messages_its_program_carries() {
    let after = open_value(translated_guest(true));
    assert!(painted(&after["got"]).contains(&"Hello".to_string()), "{after}");
}

#[test]
fn control_a_guest_whose_program_carries_no_messages_paints_no_key() {
    let after = open_value(translated_guest(false));
    let texts = painted(&after["got"]);
    assert!(!texts.iter().any(|t| t.contains("greeter:hello") || t == "Hello"), "{after}");
}

#[test]
fn a_guest_create_form_save_without_an_id_is_admitted() {
    let mut program = guest();
    program["orbitals"][0]["entity"]["fields"] = json!([{ "name": "id", "type": "string", "required": true }, { "name": "text", "type": "string" }]);
    program["orbitals"][0]["traits"][0]["stateMachine"]["events"] = json!([{ "key": "SAVE", "name": "Save", "payloadSchema": [
        { "name": "data", "type": "object", "entity": "DiaryNote", "required": true, "properties": [
            { "name": "id", "type": "string", "required": true }, { "name": "text", "type": "string" }
        ] }
    ] }]);
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!(
        { "from": "ready", "to": "ready", "event": "SAVE", "effects": [["render-ui", "main", { "type": "typography", "content": "saved" }]] }
    ));
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "SAVE", "effects": [
            ["program/dispatch", "Diary.DiaryList.SAVE", { "data": { "text": "new" } }, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]));
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": program })).unwrap()).unwrap();
    let after = run(&kernel, "SAVE");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(painted(&after["got"]).contains(&"saved".to_string()), "{after}");
}

fn shop_with_item_page() -> serde_json::Value {
    let item = json!({
        "name": "ItemT", "linkedEntity": "ShopItem",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                ["render-ui", "main", { "type": "typography", "content": ["str/concat", "item ", ["object/get", "@payload", "id", "none"]] }]
            ] }] }
    });
    json!({
        "name": "Shop", "typeContractVersion": 1,
        "orbitals": [shop_orbital("Main", "ShopItem", json!([item, paints("TreeT", "tree ran")]), json!([
            { "name": "Item", "path": "/items/:id", "traits": [{ "ref": "ItemT" }] },
            { "name": "Tree", "path": "/items/tree", "traits": [{ "ref": "TreeT" }] }
        ]))]
    })
}

#[test]
fn a_guest_route_mount_carries_the_route_params_as_a_client_page_mount_does() {
    let (_, after) = open_shop(shop_with_item_page(), json!({ "route": "/items/i-7" }));
    assert!(painted(&after["got"]).contains(&"item i-7".to_string()), "{after}");
}

// G-CROSS-839 (owner 2026-11-25): an open that names no route gives its page no route values; the path's
// parameter names are never values.
#[test]
fn a_guest_opened_on_no_route_gives_a_parameterised_page_no_route_values() {
    let (_, after) = open_shop(shop_with_item_page(), json!({}));
    assert_eq!(mounted(&after["got"]), ["ItemT"], "the first route page mounts: {after}");
    assert!(painted(&after["got"]).contains(&"item none".to_string()), "{after}");
}

#[test]
fn control_a_literal_guest_route_opens_its_own_page_not_the_param_sibling() {
    let (_, after) = open_shop(shop_with_item_page(), json!({ "route": "/items/tree" }));
    assert_eq!(mounted(&after["got"]), ["TreeT"], "{after}");
}

fn external_listen_program() -> serde_json::Value {
    let arm = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    json!({
        "name": "ExternalListen",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "ShopItem", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "shopitem", "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] }],
            "traits": [
                { "name": "Fetcher", "linkedEntity": "ShopItem", "emits": [{ "event": "LOADED", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      arm("INIT", json!([])),
                      arm("FETCH", json!([["fetch", "ShopItem", { "emit": { "success": "READ", "failure": "FAILED" } }]])),
                      arm("READ", json!([["emit", "LOADED", { "data": "@payload.data" }]])),
                      arm("FAILED", json!([]))
                  ] } },
                { "name": "Counter", "linkedEntity": "Tally",
                  "listens": [{ "event": "LOADED", "triggers": "GOT", "source": { "kind": "trait", "trait": "Fetcher" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      arm("INIT", json!([])),
                      arm("GOT", json!([["set", "@entity.n", ["array/len", "@payload.data"]], ["render-ui", "main", { "type": "typography", "content": ["str/concat", "counted ", ["array/len", "@payload.data"]] }]]))
                  ] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Fetcher" }, { "ref": "Counter" }] }]
        }]
    })
}

#[test]
fn a_guest_listener_hears_an_external_emit_from_a_fetch_completion() {
    let (kernel, _) = open_shop(external_listen_program(), json!({ "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "a" }, { "id": "i2", "name": "b" }] }] }));
    let after = shop_event(&kernel, "STEP", json!({ "address": "Fetcher.FETCH" }));
    let moves: Vec<String> = after["got"]["outcomes"].as_array().into_iter().flatten().map(|o| format!("{}.{}", o["trait"].as_str().unwrap_or(""), o["event"].as_str().unwrap_or(""))).collect();
    assert!(moves.contains(&"Counter.GOT".to_string()), "the listener ran: {moves:?} {after}");
    assert!(painted(&after["got"]).contains(&"counted 2".to_string()), "{after}");
}


#[test]
fn a_guest_listener_embedded_by_another_trait_hears_an_emit_from_a_fetch_completion() {
    let mut program = external_listen_program();
    let traits = program["orbitals"][0]["traits"].as_array_mut().unwrap();
    traits.push(json!({ "name": "Shell", "linkedEntity": "Tally",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Counter"] }]] }
        ] } }));
    program["orbitals"][0]["pages"][0]["traits"] = json!([{ "ref": "Shell" }, { "ref": "Fetcher" }, { "ref": "Counter" }]);
    let (kernel, _) = open_shop(program, json!({ "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "a" }, { "id": "i2", "name": "b" }] }] }));
    let after = shop_event(&kernel, "STEP", json!({ "address": "Fetcher.FETCH" }));
    let moves: Vec<String> = after["got"]["outcomes"].as_array().into_iter().flatten().map(|o| format!("{}.{}", o["trait"].as_str().unwrap_or(""), o["event"].as_str().unwrap_or(""))).collect();
    assert!(moves.contains(&"Counter.GOT".to_string()), "the embedded listener ran: {moves:?} {after}");
}

#[test]
fn a_guest_listener_naming_its_emitter_by_id_hears_an_emit_from_a_fetch_completion() {
    let mut program = external_listen_program();
    program["orbitals"][0]["traits"][0]["id"] = json!("trt_FETCHER");
    program["orbitals"][0]["traits"][1]["listens"][0]["source"]["traitId"] = json!("trt_FETCHER");
    let (kernel, _) = open_shop(program, json!({ "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "a" }, { "id": "i2", "name": "b" }] }] }));
    let after = shop_event(&kernel, "STEP", json!({ "address": "Fetcher.FETCH" }));
    let moves: Vec<String> = after["got"]["outcomes"].as_array().into_iter().flatten().map(|o| format!("{}.{}", o["trait"].as_str().unwrap_or(""), o["event"].as_str().unwrap_or(""))).collect();
    assert!(moves.contains(&"Counter.GOT".to_string()), "the listener matched its emitter by id: {moves:?} {after}");
}

#[test]
fn a_guest_runs_its_client_traits_itself_so_a_client_listener_on_its_page_hears_emits() {
    let mut program = external_listen_program();
    program["orbitals"][0]["traits"][1]["dispatch"] = json!("client");
    let (kernel, _) = open_shop(program, json!({ "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "a" }, { "id": "i2", "name": "b" }] }] }));
    let after = shop_event(&kernel, "STEP", json!({ "address": "Fetcher.FETCH" }));
    let moves: Vec<String> = after["got"]["outcomes"].as_array().into_iter().flatten().map(|o| format!("{}.{}", o["trait"].as_str().unwrap_or(""), o["event"].as_str().unwrap_or(""))).collect();
    assert!(moves.contains(&"Counter.GOT".to_string()), "no browser runs a guest's [client] trait, so the guest does: {moves:?} {after}");
    assert!(painted(&after["got"]).contains(&"counted 2".to_string()), "{after}");
}

#[test]
fn a_guest_holds_an_emit_for_a_page_trait_until_its_init_has_run() {
    let mut program = external_listen_program();
    // The fetcher loads at its own INIT, ahead of the counter on the page: the counter's INIT paints zero, so a GOT
    // delivered before it would be wiped (EXEC-SEED-2 holds it until after).
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = json!([["fetch", "ShopItem", { "emit": { "success": "READ", "failure": "FAILED" } }]]);
    program["orbitals"][0]["traits"][1]["dispatch"] = json!("client");
    program["orbitals"][0]["traits"][1]["stateMachine"]["transitions"][0]["effects"] = json!([["set", "@entity.n", 0], ["render-ui", "main", { "type": "typography", "content": "counted 0" }]]);
    let (_, opened) = open_shop(program, json!({ "rows": [{ "entity": "ShopItem", "rows": [{ "id": "i1", "name": "a" }, { "id": "i2", "name": "b" }] }] }));
    let moves: Vec<String> = opened["got"]["outcomes"].as_array().into_iter().flatten().filter(|o| o["trait"] == "Counter").map(|o| o["event"].as_str().unwrap_or("").to_string()).collect();
    assert_eq!(moves, ["INIT", "GOT"], "the counter's GOT waits for its INIT: {opened}");
    assert!(painted(&opened["got"]).contains(&"counted 2".to_string()), "{opened}");
}

fn gated_shop(sign_in: Option<&str>) -> serde_json::Value {
    let mut program = shop();
    if let Some(route) = sign_in {
        program["site"] = json!({ "signIn": route });
    }
    program["orbitals"][0]["pages"][2]["access"] = json!("authenticated");
    let signer = serde_json::to_value(crate::support::identity::program(&[])).unwrap();
    let mut orbital = signer["orbitals"][0].clone();
    orbital["pages"] = json!([{ "name": "SignerBg", "path": "", "protocol": "boot", "traits": [{ "ref": crate::support::identity::SIGNER }] }]);
    program["orbitals"].as_array_mut().unwrap().push(orbital);
    program
}

fn signing_opener() -> Arc<RuntimeKernel> {
    opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", "@payload.options", { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] },
        { "from": "idle", "to": "idle", "event": "NAV", "effects": [
            ["program/navigate", { "guest": "@entity.guest", "route": "@payload.route" }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "SIGN", "effects": [
            ["program/dispatch", "TestSigner.SIGN_IN", { "token": "@payload.token" }, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]))
}

#[test]
fn an_anonymous_guest_is_denied_an_authenticated_page_and_mounts_nothing() {
    let kernel = signing_opener();
    shop_event(&kernel, "GO", json!({ "program": gated_shop(Some("/login")), "options": { "integrations": "live" } }));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/other" }));
    assert_eq!(after["got"]["access"], json!({ "verdict": "denied", "signIn": "/login", "returnTo": "/other" }), "{after}");
    assert!(!painted(&after["got"]).contains(&"other ran".to_string()), "a denied page paints nothing: {after}");
    assert!(after["got"].get("route").is_none(), "a denied navigate names no route: {after}");
}

#[test]
fn control_a_public_page_admits_an_anonymous_guest() {
    let kernel = signing_opener();
    shop_event(&kernel, "GO", json!({ "program": gated_shop(Some("/login")), "options": { "integrations": "live" } }));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/list" }));
    assert_eq!(after["got"]["access"], json!({ "verdict": "admitted" }), "{after}");
}

#[test]
fn a_signed_in_guest_is_admitted_to_the_authenticated_page_and_it_mounts() {
    let kernel = signing_opener();
    shop_event(&kernel, "GO", json!({ "program": gated_shop(Some("/login")), "options": { "integrations": "live" } }));
    shop_event(&kernel, "SIGN", json!({ "token": crate::support::identity::token("u1", json!({})) }));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/other" }));
    assert_eq!(after["got"]["access"], json!({ "verdict": "admitted", "viewer": "u1" }), "{after}");
    assert!(painted(&after["got"]).contains(&"other ran".to_string()), "{after}");
}

#[test]
fn opening_a_guest_on_an_authenticated_route_denies_it_and_still_runs_boot() {
    let (_, after) = open_shop(gated_shop(Some("/login")), json!({ "route": "/other" }));
    assert_eq!(after["got"]["access"], json!({ "verdict": "denied", "signIn": "/login", "returnTo": "/other" }), "{after}");
    let texts = painted(&after["got"]);
    assert!(texts.contains(&"boot ran".to_string()) && !texts.contains(&"other ran".to_string()), "{after}");
}

#[test]
fn edge_an_app_with_no_sign_in_route_is_denied_with_none_named() {
    let kernel = signing_opener();
    shop_event(&kernel, "GO", json!({ "program": gated_shop(None), "options": { "integrations": "live" } }));
    let after = shop_event(&kernel, "NAV", json!({ "route": "/other" }));
    assert_eq!(after["got"]["access"], json!({ "verdict": "denied", "returnTo": "/other" }), "{after}");
}

struct TickMeter(std::sync::atomic::AtomicU64);

impl orbital_core_base::cost::CostMeter for TickMeter {
    fn now_ns(&self) -> u64 {
        self.0.fetch_add(10, std::sync::atomic::Ordering::SeqCst)
    }
    fn allocations(&self) -> (u64, u64) {
        (0, 0)
    }
}

fn costed_opener() -> Arc<RuntimeKernel> {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "ADD_COSTED", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "text": "hello" }, { "guest": "@entity.guest", "cost": true, "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "ADD_PLAIN", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "text": "hello" }, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "ADD_BAD_COST", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "text": "hello" }, { "guest": "@entity.guest", "cost": "yes", "emit": emit() }]
        ] }
    ]));
    kernel.set_cost_meter(Some(Arc::new(TickMeter(std::sync::atomic::AtomicU64::new(0)))));
    run(&kernel, "GO");
    kernel
}

#[test]
fn a_guest_dispatch_that_asks_for_cost_answers_each_outcomes_cost() {
    let kernel = costed_opener();
    let after = run(&kernel, "ADD_COSTED");
    let outcome = &after["got"]["outcomes"][0];
    assert_eq!(outcome["trait"], "DiaryList", "{after}");
    assert!(outcome["cost"]["ns"].as_f64().is_some_and(|ns| ns > 0.0), "{after}");
}

#[test]
fn control_a_guest_dispatch_that_does_not_ask_for_cost_answers_none_and_a_non_boolean_cost_is_refused() {
    let kernel = costed_opener();
    let after = run(&kernel, "ADD_PLAIN");
    assert!(after["got"]["outcomes"][0].get("cost").is_none(), "{after}");
    let refused = run(&kernel, "ADD_BAD_COST");
    assert!(
        refused["refused"].to_string().contains("options.cost must be a boolean"),
        "{refused}"
    );
}

#[test]
fn a_guest_holds_bytes_while_open_and_its_opener_holds_none_of_them_once_it_closes() {
    let (kernel, _, _) = opened();
    let empty = kernel.held_bytes().unwrap().guests;
    run(&kernel, "ADD");
    let with_note = kernel.held_bytes().unwrap().guests;
    assert!(with_note > empty, "a note the guest persisted is held: {empty} -> {with_note}");
    run(&kernel, "CLOSE");
    assert_eq!(kernel.held_bytes().unwrap().guests, 0, "nothing of a closed guest is held");
}

// EXEC-COST-2: held memory is counted per table, not estimated.
#[test]
fn the_stats_read_answers_the_bytes_each_table_holds() {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "STATS", "effects": [
            ["program/inputs", { "stats": true, "held": true }, { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "COUNTS", "effects": [
            ["program/inputs", { "stats": true }, { "emit": emit() }]
        ] }
    ]));
    run(&kernel, "GO");
    let counts = run(&kernel, "COUNTS");
    assert!(counts["got"]["stats"]["activeInstances"].as_f64().is_some(), "{counts}");
    assert_eq!(counts["got"]["stats"].get("heldBytes"), None, "control: only `held` walks what is held: {counts}");
    let after = run(&kernel, "STATS");
    let held = &after["got"]["stats"]["heldBytes"];
    assert!(held["frames"].as_f64().is_some_and(|b| b > 0.0), "the opener's own frame is held: {after}");
    for table in ["rows", "guests", "arenas"] {
        assert!(held[table].as_f64().is_some(), "{table}: {after}");
    }
}

fn settled_opener() -> (Arc<RuntimeKernel>, Arc<std::sync::atomic::AtomicUsize>) {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "CLOSE", "effects": [
            ["program/close", "@entity.guest", { "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "CLOSE_STRAY", "effects": [
            ["program/close", "no-such-guest", { "emit": emit() }]
        ] }
    ]));
    let settled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&settled);
    kernel.set_memory_settler(Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    (kernel, settled)
}

#[test]
fn a_guests_open_and_its_close_each_hand_the_host_its_freed_memory() {
    let (kernel, settled) = settled_opener();
    run(&kernel, "GO");
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 1, "the open settles once its transient forms are dropped");
    run(&kernel, "CLOSE");
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 2, "the close settles once the guest's kernel is dropped");
}

// G-CROSS-361: a step over a file-sized payload hands the host its freed memory; a small one does not.
#[test]
fn a_step_over_a_payload_past_the_declared_threshold_settles_memory_and_a_small_one_does_not() {
    let kernel = opener(json!([]));
    let settled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&settled);
    kernel.set_memory_settler(Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    let answer = |text: String| {
        let payload: Value = from_json_value(&json!({ "value": text })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "ANSWERED", payload).unwrap();
    };
    answer("x".repeat(100_000));
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 0, "control: no threshold declared, no settle");
    kernel.set_memory_settle_threshold(50_000);
    answer("x".repeat(100));
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 0, "a small payload does not settle");
    answer("x".repeat(100_000));
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 1, "a payload past the threshold settles once");
}

// G-CROSS-361: a small event whose step builds a large value settles on what the step produced.
#[test]
fn a_step_that_builds_a_large_value_from_a_small_event_settles_memory() {
    let kernel = opener(json!([{ "from": "idle", "to": "idle", "event": "BUILD", "effects": [
        ["set", "@entity.got", ["str/repeat", "x", 100000]]
    ] }]));
    let settled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&settled);
    kernel.set_memory_settler(Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    kernel.set_memory_settle_threshold(50_000);
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "BUILD", Value::Null).unwrap();
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 1, "the step's own large value settles it");
}

// G-CROSS-361 / G-ORB-639: a registered program's `tree/fold` is answered from the table parsed at registration.
#[test]
fn a_registered_pmap_over_a_tree_fold_reads_the_program_table_and_equals_the_map() {
    let declaration = json!({"name":"Value","type":"union","values":["string","array"],"properties":{
        "string":{"type":"string"},
        "array":{"type":"array","items":{"type":"union","values":["Value"]}}
    }})
    .to_string();
    let lambda = json!(["fn", ["x", "i"], ["array/append",
        ["tree/fold", ["quote", r#"["a",["b",["c"]],"d"]"#],
            ["fn", ["n", "k"], ["if", ["validate/array", "@n"], ["array/flatten", "@k"], ["list", "@n"]]], "Value", declaration],
        "@x"]]);
    let items: Vec<i64> = (0..200).collect();
    let before_registration = orbital_core_eval::evaluator::operators::tree::definition_parses();
    let kernel = opener(json!([{ "from": "idle", "to": "idle", "event": "FOLD", "effects": [
        ["set", "@entity.got", ["array/pmap", items.clone(), lambda.clone()]],
        ["set", "@entity.refused", ["array/map", items, lambda]]
    ] }]));
    let registered = orbital_core_eval::evaluator::operators::tree::definition_parses();
    assert!(registered > before_registration, "registration parses the program's declaration");
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "FOLD", Value::Null).unwrap();
    assert_eq!(
        orbital_core_eval::evaluator::operators::tree::definition_parses(),
        registered,
        "the step read the declaration from the program table and parsed nothing"
    );
    let entity = entity(&kernel);
    assert_eq!(entity["got"], entity["refused"]);
    assert_eq!(entity["got"].as_array().map(Vec::len), Some(200));
}

// G-BEHAVIORS-280: a hosted app closed and opened again must free everything that held its program.
#[test]
fn twenty_opens_and_closes_return_the_held_programs_and_bytes_to_baseline() {
    let (kernel, _) = settled_opener();
    let baseline = kernel.held_bytes().unwrap();
    assert!(baseline.program > 0, "the opener's registered program is counted: {baseline:?}");
    let mut gone = Vec::new();
    for round in 0..20 {
        let after = run(&kernel, "GO");
        let handle = after["guest"].as_str().unwrap_or_default().to_string();
        let guest = kernel.guest_kernel(&handle).unwrap_or_else(|| panic!("round {round}: the guest is open: {after}"));
        let open = kernel.held_bytes().unwrap();
        assert!(open.guests > baseline.guests, "round {round}: an open guest's program and rows are counted: {open:?}");
        gone.push(Arc::downgrade(&guest));
        drop(guest);
        run(&kernel, "CLOSE");
        assert!(kernel.guest_kernel(&handle).is_none(), "round {round}: the closed guest is not reachable");
        let closed = kernel.held_bytes().unwrap();
        assert_eq!(closed.guests, baseline.guests, "round {round}: nothing of the closed guest is held");
        assert_eq!(closed.program, baseline.program, "round {round}: the opener's program is unchanged");
    }
    let alive = gone.iter().filter(|kernel| kernel.upgrade().is_some()).count();
    assert_eq!(alive, 0, "no closed guest's kernel (registered program, snapshot, lazy cache) survives its close");
}

#[test]
fn control_closing_an_unknown_guest_is_refused_and_settles_nothing() {
    let (kernel, settled) = settled_opener();
    let refused = run(&kernel, "CLOSE_STRAY");
    assert!(refused["refused"]["error"].as_str().is_some_and(|e| e.contains("guest")), "{refused}");
    assert_eq!(settled.load(std::sync::atomic::Ordering::SeqCst), 0);
}

fn local_opener(options: serde_json::Value) -> Arc<RuntimeKernel> {
    opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] }
    ]))
}

#[test]
fn a_local_guest_opens_in_this_kernel_and_answers_its_page() {
    let kernel = local_opener(json!({ "local": true }));
    let after = run(&kernel, "GO");
    assert!(after["guest"].as_str().is_some_and(|g| g.starts_with("guest-")), "{after}");
}

#[test]
fn control_a_local_guest_that_asks_for_grants_is_refused_naming_them() {
    let kernel = local_opener(json!({ "local": true, "grants": { "env": ["PATH"] } }));
    let after = run(&kernel, "GO");
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("local") && e.contains("grants")), "{after}");
}

/// A guest whose READ answers what `os/getenv` returned for ORB_T_EMULATOR and ORB_T_OTHER.
fn env_reading_guest() -> serde_json::Value {
    json!({
        "name": "Envy", "typeContractVersion": 1, "osGrants": { "env": ["ORB_T_EMULATOR", "ORB_T_OTHER"] },
        "orbitals": [{ "name": "Envy",
            "entity": { "name": "Seen", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Reader", "linkedEntity": "Seen",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "READ", "effects": [["os/getenv", "@payload.name", { "emit": { "success": "GOT", "failure": "MISSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "GOT", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "value:", ["default", "@payload.value.value", "unset"]] }]] },
                        { "from": "idle", "to": "idle", "event": "MISSED", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "refused:", "@payload.error"] }]] }
                    ] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Reader" }] }] }]
    })
}

/// An opener holding `kernel: { guest: [spawn] }` and the env grant `held`, opening the env guest locally with `env`.
fn local_env_opener(held: serde_json::Value, env: serde_json::Value) -> Arc<RuntimeKernel> {
    local_env_opener_of(env_reading_guest(), held, env)
}

fn local_env_opener_of(guest: serde_json::Value, held: serde_json::Value, env: serde_json::Value) -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "env": held },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "local": true, "env": env }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "READ", "effects": [["program/dispatch", "Envy.Reader.READ", { "name": "@payload.name" }, { "guest": "@entity.guest", "local": true, "emit": emit() }]] },
                    { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                ] }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    kernel
}

fn local_env_read(kernel: &RuntimeKernel, name: &str) -> serde_json::Value {
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "READ", from_json_value(&json!({ "name": name })).unwrap()).unwrap();
    entity(kernel)
}

#[test]
fn a_local_guest_opened_with_env_reads_it_through_os_getenv() {
    let kernel = local_env_opener(json!(["ORB_T_EMULATOR"]), json!({ "ORB_T_EMULATOR": "127.0.0.1:9099" }));
    let after = local_env_read(&kernel, "ORB_T_EMULATOR");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(painted(&after["got"]).contains(&"value:127.0.0.1:9099".to_string()), "{after}");
}

/// [`env_reading_guest`] whose READ runs `effects`.
fn env_guest_reading(effects: serde_json::Value) -> serde_json::Value {
    let mut guest = env_reading_guest();
    guest["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][1]["effects"] = effects;
    guest
}

#[test]
fn a_local_guests_keyed_os_getenv_reads_its_env() {
    let guest = env_guest_reading(json!([["os/getenv", "@payload.name", { "key": "k", "emit": { "success": "GOT", "failure": "MISSED" } }]]));
    let kernel = local_env_opener_of(guest, json!(["ORB_T_EMULATOR"]), json!({ "ORB_T_EMULATOR": "127.0.0.1:9099" }));
    let after = local_env_read(&kernel, "ORB_T_EMULATOR");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(painted(&after["got"]).contains(&"value:127.0.0.1:9099".to_string()), "{after}");
}

#[test]
fn a_local_guests_second_ask_in_a_step_reads_its_env() {
    let guest = env_guest_reading(json!([
        ["os/cwd", { "emit": { "success": "INIT", "failure": "INIT" } }],
        ["os/getenv", "@payload.name", { "emit": { "success": "GOT", "failure": "MISSED" } }]
    ]));
    let kernel = local_env_opener_of(guest, json!(["ORB_T_EMULATOR"]), json!({ "ORB_T_EMULATOR": "127.0.0.1:9099" }));
    let after = local_env_read(&kernel, "ORB_T_EMULATOR");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(painted(&after["got"]).contains(&"value:127.0.0.1:9099".to_string()), "{after}");
}

#[test]
fn control_a_name_a_local_guest_was_not_given_reads_unset() {
    let kernel = local_env_opener(json!(["ORB_T_EMULATOR"]), json!({ "ORB_T_EMULATOR": "127.0.0.1:9099" }));
    let after = local_env_read(&kernel, "ORB_T_OTHER");
    assert!(painted(&after["got"]).contains(&"value:unset".to_string()), "{after}");
}

#[test]
fn edge_a_local_guests_env_needs_the_openers_env_grant_for_each_name() {
    let kernel = local_env_opener(json!([]), json!({ "ORB_T_EMULATOR": "127.0.0.1:9099" }));
    let after = entity(&kernel);
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("ORB_T_EMULATOR")), "{after}");
}

#[test]
fn a_browser_opener_whose_orbital_has_its_own_grants_still_holds_the_app_level_guest_grant() {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "env": ["ORB_T_EMULATOR"] },
        "orbitals": [{
            "name": "Main", "osGrants": { "env": ["ORB_T_OWN"] },
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener", "linkedEntity": "Run", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "local": true, "env": { "ORB_T_EMULATOR": "127.0.0.1:9099" } }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                ] }
            }]
        }]
    }))
    .unwrap();
    let kernel = crate::support::TestKernel::client().register(schema);
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": env_reading_guest() })).unwrap()).unwrap();
    let after = entity(&kernel);
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(after["guest"].as_str().is_some_and(|g| !g.is_empty()), "{after}");
}

const JWS_FIXTURE: &str = include_str!("../../../../tests/fixtures/security/jws-verify.json");

fn sealing_guest() -> serde_json::Value {
    json!({
        "name": "Gatehouse",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Gatehouse",
            "entity": { "name": "Gate", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Bearer",
                "linkedEntity": "Gate",
                "emits": [
                    { "event": "VERIFIED", "payloadSchema": [
                        { "name": "verified", "type": "Verified", "required": true },
                        { "name": "note", "type": "string", "required": false }] },
                    { "event": "PLAIN_DONE", "payloadSchema": [{ "name": "note", "type": "string", "required": false }] }
                ],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "RELAY", "effects": [
                            ["let", [["v", ["jws/verify", "@payload.token", "@payload.keys", { "issuer": "https://issuer.test", "audience": "app-1" }]]],
                                ["emit", "VERIFIED", { "verified": "@v", "note": "kept" }]]
                        ] },
                        { "from": "idle", "to": "idle", "event": "PLAIN", "effects": [["emit", "PLAIN_DONE", { "note": "plain" }]] }
                    ]
                }
            }],
            "pages": [{ "name": "GatePage", "path": "/gate", "traits": [{ "ref": "Bearer" }] }]
        }]
    })
}

fn sealing_opener() -> Arc<RuntimeKernel> {
    opener(json!([
        { "from": "idle", "to": "idle", "event": "GO", "effects": [
            ["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]
        ] },
        { "from": "idle", "to": "idle", "event": "RELAY", "effects": [
            ["program/dispatch", "Gatehouse.Bearer.RELAY", { "token": "@payload.token", "keys": "@payload.keys" }, { "guest": "@entity.guest", "emit": emit() }]
        ] },
        { "from": "idle", "to": "idle", "event": "PLAIN", "effects": [
            ["program/dispatch", "Gatehouse.Bearer.PLAIN", {}, { "guest": "@entity.guest", "emit": emit() }]
        ] }
    ]))
}

fn guest_emit(answer: &serde_json::Value, event: &str) -> serde_json::Value {
    answer["got"]["emitted"]
        .as_array()
        .and_then(|all| all.iter().find(|e| e["event"] == event))
        .map(|e| e["payload"].clone())
        .unwrap_or_else(|| panic!("{event} is in the guest's answer: {answer}"))
}

#[test]
fn a_guest_answer_carries_a_sealed_verified_as_its_stub_and_reaches_the_success_route() {
    let kernel = sealing_opener();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": sealing_guest() })).unwrap()).unwrap();
    let fixture: serde_json::Value = from_json_str(JWS_FIXTURE).unwrap();
    let credential = json!({ "token": fixture["tokens"]["rs256_valid"].clone(), "keys": fixture["keys"].clone() });
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "RELAY", from_json_value(&credential).unwrap()).unwrap();
    let after = entity(&kernel);
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "the answer reached the success route: {after}");
    let payload = guest_emit(&after, "VERIFIED");
    assert_eq!(payload["verified"], json!({ "sealed": "Verified" }), "no claims leave the guest: {payload}");
    assert_eq!(payload["note"], json!("kept"), "control: the other field stays");
}

#[test]
fn control_a_guest_answer_with_no_sealed_field_is_unchanged() {
    let kernel = sealing_opener();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": sealing_guest() })).unwrap()).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "PLAIN", Value::Null).unwrap();
    let after = entity(&kernel);
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert_eq!(guest_emit(&after, "PLAIN_DONE"), json!({ "note": "plain" }), "{after}");
}

// G-CROSS-708 (owner 2026-11-19), P-058 W19b: a hosted split guest's kernel keeps its own clock and hands each due tick to
// its host, so a guest a hook drives finishes its timers whether or not a viewer streams it; a viewer's stream paints what
// they moved and runs none itself, and a closed guest's clock stops.
mod host_ticks_unwatched_guests {
    use super::*;
    use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counts {
        passes: AtomicUsize,
        dues: AtomicUsize,
    }

    struct CountingHost {
        kernel: Arc<RuntimeKernel>,
        counts: Arc<Counts>,
    }

    fn until(what: &str, ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn ticking_guest() -> serde_json::Value {
        json!({
            "name": "Beating",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Work",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
                "traits": [{ "name": "Beat", "linkedEntity": "Job",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                    "ticks": [{ "name": "beat", "interval": 20, "runsInBackground": true, "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] }] }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Beat" }] }]
            }]
        })
    }

    fn open_ticking(kernel: &RuntimeKernel) -> String {
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": ticking_guest() })).unwrap()).unwrap();
        entity(kernel)["guest"].as_str().unwrap().to_string()
    }

    impl GuestHost for CountingHost {
        fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg")))
        }
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
            self.kernel.register_schema(schema).map_err(|e| e.to_string())
        }
        fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn tick_pass(&self) -> Result<orbital_core_runtime::resumable::DispatchOutcomes, String> {
            self.counts.passes.fetch_add(1, Ordering::SeqCst);
            Ok(Default::default())
        }
        fn due(&self, due: orbital_core_runtime::tick_clock::DueTicks) {
            self.counts.dues.fetch_add(1, Ordering::SeqCst);
            for orbital_core_runtime::TickRef { trait_name, tick } in due {
                self.kernel.send_due_tick(trait_name.as_str(), tick.as_str());
            }
        }
        fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host delivers no inbound hook")))
        }
        fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
            done(Err("this guest's host opens no .lolo leg".to_string()))
        }
        fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
            (ask.done)(Err("this guest's host runs no single step".to_string()))
        }
    }

    struct CountingHosting(Arc<CountingHost>);

    impl GuestHosting for CountingHosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    fn hosted_opener(counts: &Arc<Counts>) -> Arc<RuntimeKernel> {
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "SHUT", "effects": [["program/close", "@entity.guest", { "emit": { "success": "ANSWERED", "failure": "REFUSED" } }]] }
        ]));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(CountingHosting(Arc::new(CountingHost { kernel: guest_kernel, counts: Arc::clone(counts) }))));
        kernel
    }

    struct CwdHosting(Arc<CountingHost>, Arc<std::sync::Mutex<Vec<Option<String>>>>);

    impl GuestHosting for CwdHosting {
        fn open(&self, _: GuestIntegrations, cwd: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            self.1.lock().unwrap().push(cwd.map(str::to_string));
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    #[test]
    fn a_hosted_guests_home_cwd_reaches_its_host_resolved_or_the_open_is_refused() {
        for (home, asked) in [(Some("/h"), vec![Some("/h/x".to_string())]), (None, Vec::new())] {
            let kernel = opener(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "split": true, "integrations": "live", "cwd": "~/x" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }]));
            let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
            let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
            let host = Arc::new(CountingHost { kernel: guest_kernel, counts: Arc::default() });
            kernel.set_guest_hosting(Arc::new(CwdHosting(host, Arc::clone(&opened))));
            kernel.set_os_anchors(orbital_core_base::os_grants::OsAnchors { home: home.map(Into::into), ..Default::default() });
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": ticking_guest() })).unwrap()).unwrap();
            assert_eq!(*opened.lock().unwrap(), asked, "home {home:?}");
        }
    }

    #[test]
    fn an_unwatched_split_guest_is_ticked_by_its_kernels_own_clock() {
        let counts = Arc::new(Counts::default());
        let kernel = hosted_opener(&counts);
        let handle = open_ticking(&kernel);
        assert!(handle.starts_with("guest-"), "{handle}");
        until("no viewer streams the guest, so its own clock hands its host the due ticks", || counts.dues.load(Ordering::SeqCst) >= 3);
        assert_eq!(counts.passes.load(Ordering::SeqCst), 0, "the clock needs no viewer's pass");
    }

    #[test]
    fn control_a_watched_guest_still_runs_its_ticks_in_its_kernel_and_its_viewer_runs_none() {
        let counts = Arc::new(Counts::default());
        let kernel = hosted_opener(&counts);
        let handle = open_ticking(&kernel);
        let guest = kernel.guest_kernel(&handle).expect("the guest is open");
        let polls = std::cell::Cell::new(0);
        until("the clock handed its host due ticks while a viewer polled", || {
            kernel.guest_live_pass(&handle).unwrap();
            polls.set(polls.get() + 1);
            // The clock's thread may still be offering the guest's mailbox as the poll returns: this host thread drains it.
            until("the poll's pass ran", || {
                guest.settle_host_work();
                counts.passes.load(Ordering::SeqCst) >= polls.get()
            });
            std::thread::sleep(std::time::Duration::from_millis(5));
            counts.dues.load(Ordering::SeqCst) >= 3
        });
        assert_eq!(counts.passes.load(Ordering::SeqCst), polls.get(), "each poll is one host pass, and the pass fires no tick");
    }

    #[test]
    fn a_pass_posted_while_the_guests_process_is_held_runs_at_the_next_poll() {
        let counts = Arc::new(Counts::default());
        let kernel = hosted_opener(&counts);
        let mut quiet = ticking_guest();
        quiet["orbitals"][0]["traits"][0]["ticks"] = json!([]);
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": quiet })).unwrap()).unwrap();
        let handle = entity(&kernel)["guest"].as_str().unwrap().to_string();
        let guest = kernel.guest_kernel(&handle).expect("the guest is open");
        let claim = guest.host_run_or_post(None, || Err(())).expect("the guest's process is free");
        kernel.guest_live_pass(&handle).unwrap();
        assert_eq!(counts.passes.load(Ordering::SeqCst), 0, "control: the held process runs no pass");
        drop(claim);
        kernel.guest_live_pass(&handle).unwrap();
        assert_eq!(counts.passes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn edge_a_closed_guest_is_ticked_no_more() {
        let counts = Arc::new(Counts::default());
        let kernel = hosted_opener(&counts);
        open_ticking(&kernel);
        until("the guest ticked", || counts.dues.load(Ordering::SeqCst) >= 1);
        run(&kernel, "SHUT");
        std::thread::sleep(std::time::Duration::from_millis(50));
        let closed = counts.dues.load(Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(counts.dues.load(Ordering::SeqCst), closed, "a closed guest's clock stopped");
    }
}

/// EXEC-METAL-7 `kernel/step`: one transition of an open guest, fired from the state and row the call names, answered as
/// data. Nothing cascades, no I/O runs, and the guest is left as it was.
// EXEC-CONC-7, EXEC-SEED-1: a guest with no host of its own has no clock of its own; its open and each dispatch into it
// run on the asking step's stamp, as program/tick { guest } does (G-ORBITAL-CORE-222).
mod guest_clock {
    use super::*;

    const PINNED: f64 = 1_700_000_000_000.0;
    const PINNED_ISO: &str = "2023-11-14T22:13:20.000Z";

    fn stamping_guest() -> serde_json::Value {
        let stamp = json!([["emit", "AT", { "t": "@now" }]]);
        json!({
            "name": "Stamping", "typeContractVersion": 1,
            "orbitals": [{ "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Clock", "linkedEntity": "Cell",
                    "emits": [{ "event": "AT", "payloadSchema": [{ "name": "t", "type": "instant" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": stamp.clone() },
                            { "from": "idle", "to": "idle", "event": "STAMP", "effects": stamp }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Clock" }] }] }]
        })
    }

    fn opened(config: KernelConfig) -> Arc<RuntimeKernel> {
        let kernel = opener_configured(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STAMP", "effects": [["program/dispatch", "G.Clock.STAMP", {}, { "guest": "@entity.guest", "emit": emit() }]] }
        ]), serde_json::Value::Null, config);
        let program: Value = from_json_value(&json!({ "program": stamping_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    fn pinned() -> KernelConfig {
        KernelConfig { clock: Some(Arc::new(|| PINNED) as orbital_core_runtime::config::DispatchClock), ..KernelConfig::new(crate::support::SCHEDULER) }
    }

    fn stamps(got: &serde_json::Value) -> Vec<String> {
        got["emitted"].as_array().map(|all| all.iter().filter_map(|e| e["payload"]["t"].as_str().map(str::to_string)).collect()).unwrap_or_default()
    }

    #[test]
    fn a_guests_open_runs_on_the_asking_steps_stamp() {
        let kernel = opened(pinned());
        assert_eq!(stamps(&entity(&kernel)["got"]), vec![PINNED_ISO.to_string()], "{}", entity(&kernel));
    }

    #[test]
    fn a_dispatch_into_a_guest_runs_on_the_asking_steps_stamp() {
        let kernel = opened(pinned());
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "STAMP", Value::Null).unwrap();
        assert_eq!(stamps(&entity(&kernel)["got"]), vec![PINNED_ISO.to_string()], "{}", entity(&kernel));
    }

    #[test]
    fn control_an_opener_on_the_wall_clock_gives_its_guest_the_wall_clock() {
        let kernel = opened(KernelConfig::new(crate::support::SCHEDULER));
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "STAMP", Value::Null).unwrap();
        let got = stamps(&entity(&kernel)["got"]);
        assert!(got.len() == 1 && got[0].as_str() > PINNED_ISO, "{}", entity(&kernel));
    }
}

// EXEC-CONC-7 (owner 2026-11-25, G-CROSS-838): two guests opened with the same `drawSeed` draw the same values, so a
// kernel that runs one program twice (the parity check) compares what it drew; without it every guest draws its own.
mod guest_draws {
    use super::*;

    fn drawing_guest() -> serde_json::Value {
        let draw = json!([["emit", "DREW", { "n": ["math/randomInt", 0, 1_000_000_000] }]]);
        json!({
            "name": "Drawing", "typeContractVersion": 1,
            "orbitals": [{ "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Dice", "linkedEntity": "Cell",
                    "emits": [{ "event": "DREW", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": draw.clone() },
                            { "from": "idle", "to": "idle", "event": "ROLL", "effects": draw }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Dice" }] }] }]
        })
    }

    /// What a guest opened with `options` drew at its mount and at one later ROLL.
    fn drawn(mut options: serde_json::Value) -> Vec<serde_json::Value> {
        options["integrations"] = json!("live");
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", "@payload.options", { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "ROLL", "effects": [["program/dispatch", "G.Dice.ROLL", {}, { "guest": "@entity.guest", "emit": emit() }]] }
        ]));
        let program: Value = from_json_value(&json!({ "program": drawing_guest(), "options": options })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let of = |kernel: &RuntimeKernel| entity(kernel)["got"]["emitted"][0]["payload"]["n"].clone();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        let first = of(&kernel);
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "ROLL", Value::Null).unwrap();
        vec![first, of(&kernel)]
    }

    #[test]
    fn two_guests_opened_with_one_draw_seed_draw_the_same_values() {
        let (a, b) = (drawn(json!({ "drawSeed": "parity" })), drawn(json!({ "drawSeed": "parity" })));
        assert!(a.iter().all(serde_json::Value::is_number), "{a:?}");
        assert_eq!(a, b);
        assert_ne!(a[0], a[1], "one guest's draws still differ from each other");
    }

    #[test]
    fn control_guests_opened_with_different_seeds_or_none_draw_their_own() {
        assert_ne!(drawn(json!({ "drawSeed": "one" })), drawn(json!({ "drawSeed": "two" })));
        assert_ne!(drawn(json!({})), drawn(json!({})));
    }

    fn bytes_guest() -> serde_json::Value {
        json!({
            "name": "Bytes", "typeContractVersion": 1,
            "orbitals": [{ "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Dice", "linkedEntity": "Cell",
                    "emits": [{ "event": "DREW", "payloadSchema": [{ "name": "b", "type": "string" }, { "name": "n", "type": "number" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "ROLL", "effects": [["random-bytes", 40, { "emit": { "success": "GOT", "failure": "NOGOT" } }]] },
                            { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "DREW", { "b": "@payload.value", "n": ["math/randomInt", 0, 1_000_000_000] }]] },
                            { "from": "idle", "to": "idle", "event": "NOGOT" }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Dice" }] }] }]
        })
    }

    /// The bytes and the next math draw a guest opened with `options` made at one ROLL.
    fn bytes_drawn(mut options: serde_json::Value) -> serde_json::Value {
        options["integrations"] = json!("live");
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", "@payload.options", { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "ROLL", "effects": [["program/dispatch", "G.Dice.ROLL", {}, { "guest": "@entity.guest", "emit": emit() }]] }
        ]));
        let program: Value = from_json_value(&json!({ "program": bytes_guest(), "options": options })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "ROLL", Value::Null).unwrap();
        let got = entity(&kernel)["got"].clone();
        got["emitted"].as_array().and_then(|emitted| emitted.iter().find(|e| e["event"] == "DREW")).map(|e| e["payload"].clone()).unwrap_or_else(|| panic!("the roll emitted DREW: {got}"))
    }

    #[test]
    fn seeded_kernels_answer_random_bytes_identically() {
        let (a, b) = (bytes_drawn(json!({ "drawSeed": "parity" })), bytes_drawn(json!({ "drawSeed": "parity" })));
        assert!(a["b"].as_str().is_some_and(|text| !text.is_empty()), "{a}");
        assert_eq!(a["b"], b["b"]);
    }

    #[test]
    fn seeded_kernels_draw_the_same_math_value_after_random_bytes() {
        let (a, b) = (bytes_drawn(json!({ "drawSeed": "parity" })), bytes_drawn(json!({ "drawSeed": "parity" })));
        assert!(a["n"].is_number(), "{a}");
        assert_eq!(a["n"], b["n"]);
    }

    #[test]
    fn control_unseeded_random_bytes_differ_between_kernels() {
        let (a, b) = (bytes_drawn(json!({})), bytes_drawn(json!({})));
        assert!(a["b"].is_string(), "{a}");
        assert_ne!(a["b"], b["b"]);
    }

    #[test]
    fn edge_a_draw_seed_is_non_empty_text() {
        for bad in [json!(7), json!(""), json!(["x"])] {
            let after = opened_with(json!({ "drawSeed": bad, "integrations": "live" }));
            assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("`drawSeed` is non-empty text")), "{after}");
        }
    }
}

mod kernel_step {
    use super::*;

    fn stepped_guest() -> serde_json::Value {
        json!({
            "name": "Stepped",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "auxiliaryEntities": [{ "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] }],
                "traits": [
                    { "name": "Src", "linkedEntity": "Cell",
                      "emits": [{ "event": "X", "payloadSchema": [{ "name": "n", "type": "number" }, { "name": "tag", "type": "string" }] }],
                      "ticks": [{ "name": "bump", "interval": 1000, "appliesTo": ["idle"], "effects": [["set", "@entity.n", 7]] }],
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                        "events": [{ "key": "GO", "name": "GO", "payloadSchema": [{ "name": "v", "type": "number" }, { "name": "who", "type": "string", "required": true }] }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "BAD", "effects": [["emit", "X", { "n": "not a number", "tag": "t" }]] },
                            { "from": "idle", "to": "idle", "event": "SHOW", "effects": [["render-ui", "main", { "type": "typography", "content": "hi" }]] },
                            { "from": "idle", "to": "busy", "event": "GO", "guard": [">", "@payload.v", 0], "effects": [
                                ["set", "@entity.n", ["+", "@payload.v", 1]],
                                ["emit", "X", { "n": "@entity.n", "tag": "t" }]
                            ] },
                            { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Note", { "text": "hi" }, { "emit": { "success": "SAVED", "failure": "UNSAVED" } }]] },
                            { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Note", { "emit": { "success": "LOADED", "failure": "UNLOADED" } }]] },
                            { "from": "idle", "to": "idle", "event": "CALL", "effects": [["os/read-file", "/etc/hosts", { "emit": { "success": "READ", "failure": "UNREAD" } }]] },
                            { "from": "idle", "to": "idle", "event": "SAVED" },
                            { "from": "idle", "to": "idle", "event": "UNSAVED" },
                            { "from": "idle", "to": "idle", "event": "LOADED" },
                            { "from": "idle", "to": "idle", "event": "UNLOADED" },
                            { "from": "idle", "to": "idle", "event": "READ" },
                            { "from": "idle", "to": "idle", "event": "UNREAD" },
                            { "from": ["idle", "busy"], "to": "idle", "event": "PING" }
                        ] } },
                    { "name": "Keyed", "linkedEntity": "Cell",
                      "listens": [{ "event": "X", "triggers": "GOT", "source": { "kind": "trait", "trait": "Src" },
                                    "guard": [">", "@payload.n", 3],
                                    "payloadMapping": { "m": ["*", "@payload.n", 10] },
                                    "key": ["str/concat", "r", "@payload.tag"] }],
                      "stateMachine": {
                        "states": [{ "name": "waiting", "isInitial": true }, { "name": "got" }],
                        "transitions": [
                            { "from": "waiting", "to": "got", "event": "GOT", "effects": [["set", "@entity.n", "@payload.m"]] }
                        ] } },
                    { "name": "Seer", "linkedEntity": "Cell",
                      "emits": [{ "event": "SAW", "payloadSchema": [{ "name": "page", "type": "string" }, { "name": "route", "type": "string" }] }],
                      "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "SAW", { "page": "@payload.page", "route": "@payload.route" }]] }
                        ] } },
                    { "name": "Sink", "linkedEntity": "Cell",
                      "listens": [{ "event": "X", "triggers": "GOT", "source": { "kind": "trait", "trait": "Src" } }],
                      "stateMachine": {
                        "states": [{ "name": "waiting", "isInitial": true }, { "name": "got" }],
                        "transitions": [
                            { "from": "waiting", "to": "got", "event": "GOT" },
                            { "from": ["waiting", "got"], "to": "waiting", "event": "PING" }
                        ] } }
                ],
                "pages": [{ "name": "HomePage", "path": "/home", "traits": [{ "ref": "Src" }] }]
            }]
        })
    }

    fn step_grant() -> serde_json::Value {
        json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] })
    }

    fn request(event: &str, payload: serde_json::Value) -> serde_json::Value {
        json!({ "trait": "Src", "from": "idle", "event": event, "payload": payload, "entity": {} })
    }

    // Native dispatch renders a declared instant as `.mmmZ` at intake; a stepped entity enters the same way.
    #[test]
    fn kernel_step_entity_canonicalises_a_declared_instant_as_dispatch_does() {
        let mut guest = stepped_guest();
        guest["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap().extend([json!({ "name": "at", "type": "instant" }), json!({ "name": "label", "type": "string" })]);
        let ping = json!({ "trait": "Src", "from": "idle", "event": "PING", "payload": {}, "entity": { "at": "2026-01-01T00:00:00Z", "label": "2026-01-01T00:00:00Z" } });
        let kernel = stepping_over(guest, step_grant(), &[ping]);
        let got = step(&kernel, 0);
        assert_eq!(got["entity"]["at"], json!("2026-01-01T00:00:00.000Z"), "{got}");
        assert_eq!(got["entity"]["label"], json!("2026-01-01T00:00:00Z"), "a non-instant string is untouched: {got}");
    }

    fn stamping_guest() -> serde_json::Value {
        let mut guest = stepped_guest();
        guest["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "at", "type": "instant" }));
        let src = &mut guest["orbitals"][0]["traits"][0]["stateMachine"];
        src["events"].as_array_mut().unwrap().push(json!({ "key": "STAMP", "name": "STAMP", "payloadSchema": [{ "name": "at", "type": "instant" }] }));
        src["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "idle", "event": "STAMP", "effects": [["set", "@entity.at", "@payload.at"]] }));
        guest
    }

    #[test]
    fn kernel_step_entry_payload_canonicalises_a_declared_instant_as_dispatch_does() {
        let stamp = json!({ "trait": "Src", "from": "idle", "event": "STAMP", "payload": { "at": "2026-01-01T00:00:00Z" }, "entity": {}, "entry": true });
        let got = step(&stepping_over(stamping_guest(), step_grant(), &[stamp]), 0);
        assert_eq!(got["entity"]["at"], json!("2026-01-01T00:00:00.000Z"), "{got}");
    }

    #[test]
    fn control_kernel_step_entry_still_refuses_a_payload_its_event_does_not_declare() {
        let stamp = json!({ "trait": "Src", "from": "idle", "event": "STAMP", "payload": { "at": 7 }, "entity": {}, "entry": true });
        let got = step(&stepping_over(stamping_guest(), step_grant(), &[stamp]), 0);
        assert!(got["entity"]["at"].is_null(), "a refused payload writes nothing: {got}");
    }

    fn asking_guest(entity: &str) -> serde_json::Value {
        let mut guest = stepped_guest();
        guest["orbitals"][0]["auxiliaryEntities"].as_array_mut().unwrap().push(json!({ "name": "Bound", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "bound", "store": "Rows", "fields": [{ "name": "id", "type": "string" }] }));
        let src = &mut guest["orbitals"][0]["traits"][0]["stateMachine"];
        src["events"].as_array_mut().unwrap().push(json!({ "key": "ASK", "name": "ASK" }));
        src["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "idle", "event": "ASK", "effects": [["fetch", entity, { "emit": { "success": "ASKED", "failure": "ASK_FAILED" } }]] }));
        guest
    }

    #[test]
    fn kernel_step_routes_a_driver_bound_ask_to_its_driver_as_dispatch_does() {
        let ask = json!({ "trait": "Src", "from": "idle", "event": "ASK", "payload": {}, "entity": {} });
        let got = step(&stepping_over(driven_guest("Bound"), step_grant(), &[ask]), 0).to_string();
        let native = run(&dispatching(driven_guest("Bound"), &["ASK"]), "D_ASK")["got"].to_string();
        let failure = "os/open: no os host configured";
        assert!(native.contains(failure), "control: native routes it to the driver: {native}");
        assert!(got.contains(failure), "kernel/step routes it the same way: {got}");
        assert!(!got.contains("no port host is configured for this kernel"), "{got}");
    }

    #[test]
    fn kernel_step_answers_a_driver_s_own_host_ask_as_dispatch_does() {
        let ask = json!({ "trait": "Src", "from": "idle", "event": "ASK", "payload": {}, "entity": {} });
        let got = step(&stepping_over(host_asking_guest(), step_grant(), &[ask]), 0).to_string();
        let native = run(&dispatching(host_asking_guest(), &["ASK"]), "D_ASK")["got"].to_string();
        for (path, text) in [("native", &native), ("step", &got)] {
            assert!(text.contains("the driver asked its host"), "{path}: the driver's os ask is answered and it replies: {text}");
            assert!(!text.contains("parked on a host ask"), "{path}: {text}");
        }
    }

    /// `driven_guest("Bound")` whose driver reads a file from its host before it replies.
    fn host_asking_guest() -> serde_json::Value {
        let mut guest = driven_guest("Bound");
        let driver = guest["orbitals"].as_array_mut().unwrap().last_mut().unwrap();
        for transition in driver["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap() {
            transition["effects"] = json!([
                ["os/read-file", "/data/rows.json", { "emit": { "success": "READ_OK", "failure": "READ_BAD" } }],
                ["emit", "STORE_FAILED", { "key": "@payload.key", "message": "the driver asked its host" }]
            ]);
        }
        guest
    }

    #[test]
    fn control_kernel_step_without_commit_still_leaves_the_guest_unchanged_after_a_driver_ask() {
        let ask = json!({ "trait": "Src", "from": "idle", "event": "ASK", "payload": {}, "entity": {} });
        let kernel = stepping_over(driven_guest("Bound"), step_grant(), &[ask]);
        let before = guest_states(&kernel);
        let got = step(&kernel, 0).to_string();
        assert!(got.contains("os/open: no os host configured"), "the ask reached its driver: {got}");
        assert_eq!(guest_states(&kernel), before, "a dry step leaves every trait of the guest, its driver's too, as it was");
    }

    #[test]
    fn control_kernel_step_answers_an_unbound_entity_from_its_own_rows_as_dispatch_does() {
        let ask = json!({ "trait": "Src", "from": "idle", "event": "ASK", "payload": {}, "entity": {} });
        let got = step(&stepping_over(driven_guest("Note"), step_grant(), &[ask]), 0).to_string();
        let native = run(&dispatching(driven_guest("Note"), &["ASK"]), "D_ASK")["got"].to_string();
        for (path, text) in [("native", &native), ("step", &got)] {
            assert!(text.contains("\"event\":\"ASKED\""), "{path} answers from its own rows: {text}");
        }
    }

    /// `asking_guest` plus a real `Rows` driver orbital whose every row verb fails the way a host-less os ask does.
    fn driven_guest(entity: &str) -> serde_json::Value {
        let mut guest = asking_guest(entity);
        let failing = |event: &str| json!({ "from": "ready", "to": "ready", "event": event, "effects": [
            ["emit", "STORE_FAILED", { "key": "@payload.key", "message": "os/open: no os host configured" }]
        ] });
        guest["orbitals"].as_array_mut().unwrap().push(json!({
            "name": "Rows",
            "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun", "stateMachine": {
                "states": [{ "name": "ready", "isInitial": true }],
                "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "ROWS_QUERY", "name": "ROWS_QUERY" }],
                "transitions": [failing("ROW_READ"), failing("ROW_LIST"), failing("ROWS_QUERY")]
            } }]
        }));
        guest
    }

    /// The stepped guest whose `Note` declares `mode` (default "instant") and whose Src `TWIN` upserts a Note with `written` fields, then fetches Notes (limit and filter) emitting LOADED, all in one transition.
    fn twin_guest(written: serde_json::Value) -> serde_json::Value {
        let mut guest = stepped_guest();
        guest["orbitals"][0]["auxiliaryEntities"][0]["fields"].as_array_mut().unwrap().push(json!({ "name": "mode", "type": "string", "default": "instant" }));
        let src = &mut guest["orbitals"][0]["traits"][0]["stateMachine"];
        src["events"].as_array_mut().unwrap().push(json!({ "key": "TWIN", "name": "TWIN" }));
        src["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "idle", "event": "TWIN", "effects": [
            ["persist", "batch", [["upsert", "Note", written]], { "emit": { "success": "SAVED", "failure": "UNSAVED" } }],
            ["fetch", "Note", { "limit": 200, "filter": ["=", ["object/get", "@entity", "text"], "hi"], "emit": { "success": "LOADED", "failure": "UNLOADED" } }]
        ] }));
        guest
    }

    /// `(native, stepped)`: what a native `program/dispatch` of TWIN into a host-less guest emitted, and what `kernel/step` of it emitted, each on its own fresh guest.
    fn twin_emits(written: serde_json::Value) -> (String, String) {
        let native = dispatching(twin_guest(written.clone()), &["TWIN"]);
        let native = run(&native, "D_TWIN")["got"].to_string();
        let stepped = step(&stepping_over(twin_guest(written), step_grant(), &[request("TWIN", json!({}))]), 0)["emits"].to_string();
        (native, stepped)
    }

    #[test]
    fn kernel_step_reads_a_row_it_just_upserted_with_its_declared_defaults_as_dispatch_does() {
        let (native, stepped) = twin_emits(json!({ "id": "n1", "text": "hi" }));
        assert!(native.contains("\"LOADED\"") && native.contains("\"mode\":\"instant\""), "native dispatch fills the default: {native}");
        assert!(stepped.contains("\"LOADED\"") && stepped.contains("\"mode\":\"instant\""), "kernel/step answers the same row: {stepped}");
    }

    #[test]
    fn control_kernel_step_keeps_an_upserted_rows_set_field_over_its_default() {
        let (native, stepped) = twin_emits(json!({ "id": "n1", "text": "hi", "mode": "digest" }));
        for (path, got) in [("native", &native), ("step", &stepped)] {
            assert!(got.contains("\"mode\":\"digest\"") && !got.contains("\"instant\""), "{path} keeps the stored value: {got}");
        }
    }

    #[test]
    fn kernel_step_checks_a_create_policy_on_the_user_as_dispatch_does() {
        let guarded = || {
            let mut guest = stepped_guest();
            guest["orbitals"][0]["auxiliaryEntities"][0]["create_policy"] = json!(["!=", "@user.role", "anonymous"]);
            guest["orbitals"][0]["traits"][0]["config"] = json!({ "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } });
            guest
        };
        let native = run(&dispatching(guarded(), &["SAVE"]), "D_SAVE")["got"].to_string();
        let stepped = step(&stepping_over(guarded(), step_grant(), &[request("SAVE", json!({}))]), 0)["emits"].to_string();
        assert_eq!(native.contains("\"SAVED\""), stepped.contains("\"SAVED\""), "the same verdict: native {native} step {stepped}");
    }

    #[test]
    fn control_kernel_step_still_answers_an_ask_on_a_plain_in_memory_entity() {
        let ask = json!({ "trait": "Src", "from": "idle", "event": "ASK", "payload": {}, "entity": {} });
        let got = step(&stepping_over(asking_guest("Cell"), step_grant(), &[ask]), 0);
        assert_eq!(got["emits"][0]["event"], json!("ASKED"), "{got}");
    }

    /// A kernel with the guest open, whose `STEP_<n>` runs `kernel/step` with `requests[n]` and keeps the answer in `got`.
    fn stepping(grants: serde_json::Value, requests: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        stepping_over(stepped_guest(), grants, requests)
    }

    fn stepping_over(guest: serde_json::Value, grants: serde_json::Value, requests: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        stepping_configured(guest, grants, requests, KernelConfig::new(crate::support::SCHEDULER))
    }

    fn stepping_configured(guest: serde_json::Value, grants: serde_json::Value, requests: &[serde_json::Value], config: KernelConfig) -> Arc<RuntimeKernel> {
        stepping_reading("kernel/step", guest, grants, requests, config)
    }

    /// [`stepping_configured`] with `op` the read each `STEP_<n>` runs (`kernel/step`, or the sibling read of its arguments).
    fn stepping_reading(op: &str, guest: serde_json::Value, grants: serde_json::Value, requests: &[serde_json::Value], config: KernelConfig) -> Arc<RuntimeKernel> {
        let mut transitions = vec![
            open_transition(),
            json!({ "from": "idle", "to": "idle", "event": "NATIVE_GO", "effects": [
                ["program/dispatch", "G.Src.GO", { "v": 4, "who": "a" }, { "guest": "@entity.guest", "emit": emit() }]
            ] }),
            json!({ "from": "idle", "to": "idle", "event": "PING", "effects": [
                ["program/dispatch", "PING", {}, { "guest": "@entity.guest", "emit": emit() }]
            ] }),
            json!({ "from": "idle", "to": "idle", "event": "STRAY", "effects": [
                ["set", "@entity.got", ["kernel/step", "no-such-guest", request("GO", json!({ "v": 4 }))]]
            ] }),
        ];
        for (n, req) in requests.iter().enumerate() {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("STEP_{n}"), "effects": [
                ["set", "@entity.got", [op, "@entity.guest", req]]
            ] }));
        }
        let kernel = opener_configured(serde_json::Value::Array(transitions), grants, config);
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    /// The guest's Src and its keyed row after a native GO, as `program/inputs { state, guest }` reflects them.
    fn reflected(frames: bool) -> (serde_json::Value, serde_json::Value) {
        let mut options = json!({ "state": "G", "guest": "@entity.guest", "emit": emit() });
        if frames {
            options["frames"] = json!(true);
        }
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "NATIVE_GO", "effects": [["program/dispatch", "G.Src.GO", { "v": 4, "who": "a" }, { "guest": "@entity.guest", "emit": emit() }]] },
            { "from": "idle", "to": "idle", "event": "REFLECT", "effects": [["program/inputs", options]] }
        ]), step_grant());
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "NATIVE_GO", Value::Null).unwrap();
        let traits = run(&kernel, "REFLECT")["got"]["state"]["traits"].clone();
        let of = |name: &str, row: &str| traits.as_array().and_then(|all| all.iter().find(|t| t["trait"] == name && t["entityId"] == row)).map(|t| t["entity"].clone()).unwrap_or_else(|| panic!("no {name} on {row}: {traits}"));
        (of("Src", "singleton"), of("Keyed", "rt"))
    }

    // A parity check compares the row a .lolo kernel holds with the frame the native kernel's next step of that trait
    // would read, which is what kernel/step answers as `before` (G-CROSS-835).
    #[test]
    fn a_guests_state_read_with_frames_answers_the_frame_each_traits_next_step_reads() {
        let (src, keyed) = reflected(true);
        assert_eq!(src["n"], json!(5), "Src's frame after GO: {src}");
        assert_eq!((keyed["id"].clone(), keyed["n"].clone()), (json!("rt"), json!(50)), "the keyed row's frame carries its id: {keyed}");
    }

    #[test]
    fn control_a_guests_state_read_without_frames_keeps_the_reflected_entity() {
        let (src, keyed) = reflected(false);
        assert_eq!(src["n"], json!(5), "{src}");
        assert!(keyed.get("id").is_none() && keyed["n"] == json!(50), "the keyed row reflects without its id: {keyed}");
    }

    /// The stepped guest holding the queue reorder grant, its Src reordering the worklist on REORDER and not on PING.
    fn reordering_guest() -> serde_json::Value {
        let mut guest = stepped_guest();
        guest["osGrants"] = json!({ "kernel": [{ "target": "queue", "kinds": ["reorder"] }] });
        guest["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!(
            { "from": "idle", "to": "idle", "event": "REORDER", "effects": [["kernel/submit", "none", [{ "queue-back": "X" }, { "queue-front": "GOT" }]]] }
        ));
        guest
    }

    // EXEC-METAL-5: a reorder is a directive applied after the step, where the worklist is. A `.lolo` kernel holds
    // the worklist, so the step answers the directives for it to apply (G-CROSS-833).
    #[test]
    fn a_step_that_reorders_the_worklist_answers_its_directives_in_written_order() {
        let reorder = json!({ "trait": "Src", "from": "idle", "event": "REORDER", "payload": {}, "entity": {} });
        let kernel = stepping_over(reordering_guest(), step_grant(), &[reorder]);
        let got = step(&kernel, 0);
        assert_eq!(got["fired"], json!(true), "{got}");
        assert_eq!(got["queue"], json!([{ "event": "X", "front": false }, { "event": "GOT", "front": true }]), "{got}");
    }

    #[test]
    fn control_a_step_that_reorders_nothing_answers_no_directive_even_after_one_that_did() {
        let reorder = json!({ "trait": "Src", "from": "idle", "event": "REORDER", "payload": {}, "entity": {} });
        let ping = json!({ "trait": "Src", "from": "idle", "event": "PING", "payload": {}, "entity": {} });
        let kernel = stepping_over(reordering_guest(), step_grant(), &[reorder, ping]);
        assert_eq!(step(&kernel, 0)["queue"].as_array().map(Vec::len), Some(2), "control: the first step reordered");
        let got = step(&kernel, 1);
        assert_eq!((got["fired"].clone(), got["queue"].clone()), (json!(true), json!([])), "{got}");
    }

    #[test]
    fn control_a_self_queue_command_in_a_host_less_guest_still_runs() {
        let mut guest = reordering_guest();
        let traits = &mut guest["orbitals"][0]["traits"][0]["stateMachine"]["transitions"];
        traits.as_array_mut().unwrap().extend([
            json!({ "from": "idle", "to": "idle", "event": "SELF", "effects": [
                ["kernel/submit", "self", [{ "queue-back": "X" }], { "emit": { "success": "QUEUED", "failure": "UNQUEUED" } }]
            ] }),
            json!({ "from": "idle", "to": "busy", "event": "QUEUED", "guard": ["=", "@payload.value.failed", null] }),
            json!({ "from": "idle", "to": "idle", "event": "UNQUEUED" }),
        ]);
        let kernel = opener(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "SELF", "effects": [
                ["program/dispatch", "G.Src.SELF", {}, { "guest": "@entity.guest", "emit": emit() }]
            ] }
        ]));
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        let after = run(&kernel, "SELF");
        assert!(after["refused"].is_null(), "{after}");
        assert_eq!(after["got"]["states"]["Src"], "busy", "{after}");
    }

    /// Host composes Label (which reads `@callsitePayload`) on SHOW, Frame (a pass-through to Label) on FRAME, and
    /// nothing on PLAIN.
    fn composing_guest() -> serde_json::Value {
        let shows = |child: &str| json!([["render-ui", "main", { "type": "stack", "children": [format!("@trait.{child}")] }]]);
        json!({
            "name": "Composing",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Host", "linkedEntity": "Cell",
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SHOW", "effects": shows("Label") },
                            { "from": "idle", "to": "idle", "event": "FRAME", "effects": shows("Frame") },
                            { "from": "idle", "to": "idle", "event": "PLAIN", "effects": [["render-ui", "main", { "type": "typography", "content": "plain" }]] }
                        ] } },
                    { "name": "Frame", "linkedEntity": "Cell",
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": shows("Label") }] } },
                    { "name": "Label", "linkedEntity": "Cell",
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "@callsitePayload.label" }]] }] } }
                ],
                "pages": [{ "name": "HomePage", "path": "/home", "traits": [{ "ref": "Host" }] }]
            }]
        })
    }

    fn composed(event: &str) -> serde_json::Value {
        let req = json!({ "trait": "Host", "from": "idle", "event": event, "payload": { "label": "hello" }, "entity": {} });
        let got = step(&stepping_over(composing_guest(), step_grant(), &[req]), 0);
        assert_eq!(got["fired"], true, "{got}");
        got
    }

    fn repaint(child: &str) -> serde_json::Value {
        json!({ "trait": child, "event": "INIT", "from": "idle", "to": "idle", "fired": true, "callsite": { "label": "hello" } })
    }

    // EXEC-RENDER-8 (G-CROSS-927): a native dispatch re-runs a composed call-site child's lifecycle arm under the
    // composing payload right after the step; a kernel stepping the guest is told, to report the same outcomes.
    #[test]
    fn a_step_composing_a_callsite_child_answers_its_repaint_with_the_composing_payload() {
        let got = composed("SHOW");
        assert_eq!(got["repaints"], json!([repaint("Label")]), "{got}");
        let painted = got["rendered"].as_array().cloned().unwrap_or_default();
        assert!(painted.iter().any(|p| p["trait"] == "Label" && p.to_string().contains("hello")), "the repaint's paint reads the composing payload: {got}");
    }

    #[test]
    fn control_a_step_composing_no_child_answers_no_repaint() {
        let got = composed("PLAIN");
        assert_eq!(got["repaints"], json!([]), "{got}");
    }

    #[test]
    fn edge_a_pass_through_child_is_repainted_before_the_child_it_composes() {
        let got = composed("FRAME");
        assert_eq!(got["repaints"], json!([repaint("Frame"), repaint("Label")]), "{got}");
    }

    fn step(kernel: &RuntimeKernel, n: usize) -> serde_json::Value {
        run(kernel, &format!("STEP_{n}"))["got"].clone()
    }

    /// The reason `kernel/step` answered for `event` when it could not run: answered as data, nothing thrown (G-STD-446).
    fn refusal(kernel: &RuntimeKernel, event: &str) -> String {
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Opener", None, event, Value::Null).unwrap();
        assert_eq!(outcomes.iter().find_map(|(_, hop)| hop.failure.clone()), None, "a refused step does not fail the asking step");
        let got = entity(kernel)["got"].clone();
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool()), (Some(false), Some(false)), "{got}");
        got["failure"].as_str().unwrap_or_default().to_string()
    }

    fn guest_states(kernel: &RuntimeKernel) -> serde_json::Value {
        run(kernel, "PING")["got"]["states"].clone()
    }

    #[test]
    fn a_step_answers_the_fired_arm_its_entity_and_its_emits_as_data() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]);
        let got = step(&kernel, 0);
        assert_eq!(got["fired"], true, "{got}");
        assert_eq!((got["from"].as_str(), got["to"].as_str()), (Some("idle"), Some("busy")), "{got}");
        assert_eq!(got["entity"]["n"], 5, "{got}");
        assert_eq!(got["emits"], json!([{ "event": "X", "payload": { "n": 5, "tag": "t" }, "completion": false, "seen": { "n": 5, "tag": "t" } }]), "{got}");
        assert_eq!((got["refused"].is_null(), &got["asks"]), (true, &json!([])), "control: a step with no ask is not refused: {got}");
    }

    fn sealing_step(event: &str) -> serde_json::Value {
        let req = json!({ "trait": "Bearer", "from": "idle", "event": event, "payload": { "token": "@payload.token", "keys": "@payload.keys" }, "entity": {} });
        let kernel = stepping_over(sealing_guest(), step_grant(), &[req]);
        let fixture: serde_json::Value = from_json_str(JWS_FIXTURE).unwrap();
        let credential = json!({ "token": fixture["tokens"]["rs256_valid"].clone(), "keys": fixture["keys"].clone() });
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP_0", from_json_value(&credential).unwrap()).unwrap();
        entity(&kernel)["got"]["emits"][0].clone()
    }

    // G-CROSS-840: the program driving a guest publishes each emit; `seen` is what a host may see of it.
    #[test]
    fn a_steps_emit_answers_what_a_host_may_see_with_a_sealed_field_as_its_stub() {
        let emit = sealing_step("RELAY");
        assert_eq!(emit["event"], "VERIFIED", "{emit}");
        assert_eq!(emit["seen"], json!({ "verified": { "sealed": "Verified" }, "note": "kept" }), "{emit}");
        assert!(emit["payload"]["verified"]["subject"].is_string(), "control: the payload the next step reads still carries the value: {emit}");
    }

    #[test]
    fn control_a_steps_emit_with_no_sealed_field_is_seen_as_it_is() {
        let emit = sealing_step("PLAIN");
        assert_eq!((&emit["seen"], &emit["payload"]), (&json!({ "note": "plain" }), &json!({ "note": "plain" })), "{emit}");
    }

    /// The guest's instance count and held frame bytes before and after one lone step of `request`.
    fn counted_around(request: serde_json::Value) -> (serde_json::Value, serde_json::Value) {
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STATS", "effects": [["program/inputs", { "stats": true, "held": true, "guest": "@entity.guest", "emit": emit() }]] },
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.stepped", ["kernel/step", "@entity.guest", request]]] }
        ]), step_grant());
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let counted = |kernel: &RuntimeKernel| {
            let stats = run(kernel, "STATS")["got"]["stats"].clone();
            json!([stats["activeInstances"], stats["heldBytes"]["frames"]])
        };
        let before = counted(&kernel);
        let stepped = run(&kernel, "STEP")["stepped"].clone();
        assert_eq!(stepped["fired"], true, "the step ran: {stepped}");
        (before, counted(&kernel))
    }

    // G-ORBITAL-CORE-317: registeredTraits counts the program's traits from the kernel registry, not the manager's empty table.
    #[test]
    fn a_guests_stats_count_its_registered_traits() {
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STATS", "effects": [["program/inputs", { "stats": true, "guest": "@entity.guest", "emit": emit() }]] }
        ]), step_grant());
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let stats = run(&kernel, "STATS")["got"]["stats"].clone();
        assert!(stats["registeredTraits"].as_f64() > Some(0.0), "{stats}");
    }

    // G-CROSS-852: the guest's instance count is answered per trait too, so a climbing count names its trait.
    #[test]
    fn a_guests_stats_count_its_instances_per_trait() {
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STATS", "effects": [["program/inputs", { "stats": true, "guest": "@entity.guest", "emit": emit() }]] }
        ]), step_grant());
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let stats = run(&kernel, "STATS")["got"]["stats"].clone();
        let traits = stats["traits"].as_array().cloned().unwrap_or_default();
        assert!(!traits.is_empty(), "{stats}");
        let total: f64 = traits.iter().filter_map(|t| t["instances"].as_f64()).sum();
        assert_eq!(Some(total), stats["activeInstances"].as_f64(), "the per-trait counts add up to the total: {stats}");
        assert!(traits.iter().all(|t| t["instances"].as_f64() > Some(0.0) && t["sessions"].as_f64() >= Some(1.0)), "control: a trait holding no instance is not listed: {stats}");
        for t in &traits {
            let by_state: f64 = t["states"].as_array().cloned().unwrap_or_default().iter().filter_map(|s| s["instances"].as_f64()).sum();
            assert_eq!(Some(by_state), t["instances"].as_f64(), "each trait's instances add up by state: {t}");
        }
    }

    // G-CROSS-836: a lone step restores the guest, so a trait the guest never mounted is not left as an instance.
    #[test]
    fn a_lone_step_of_a_trait_the_guest_never_mounted_leaves_no_instance_and_no_frame() {
        let (before, after) = counted_around(json!({ "trait": "Sink", "from": "waiting", "event": "PING", "payload": {}, "entity": {} }));
        assert_eq!(before, after, "the guest's counters");
    }

    #[test]
    fn edge_a_lone_step_naming_no_entity_leaves_no_instance_and_no_frame_either() {
        let (before, after) = counted_around(json!({ "trait": "Sink", "from": "waiting", "event": "PING", "payload": {} }));
        assert_eq!(before, after, "the guest's counters");
    }

    #[test]
    fn a_lone_step_that_writes_its_row_leaves_the_guest_holding_no_more_frame_bytes() {
        let (before, after) = counted_around(json!({ "trait": "Src", "from": "idle", "event": "GO", "payload": { "v": 4, "who": "a" }, "entity": { "id": "x", "n": 3 } }));
        assert_eq!(before, after, "the guest's counters");
    }

    #[test]
    fn edge_a_lone_step_that_writes_a_row_it_was_not_given_leaves_no_more_frame_bytes_either() {
        let (before, after) = counted_around(json!({ "trait": "Src", "from": "idle", "event": "GO", "payload": { "v": 4, "who": "a" } }));
        assert_eq!(before, after, "the guest's counters");
    }

    #[test]
    fn control_a_lone_step_of_a_mounted_trait_keeps_its_instance() {
        let (before, after) = counted_around(json!({ "trait": "Src", "from": "idle", "event": "PING", "payload": {}, "entity": {} }));
        assert_eq!(before, after, "the guest's counters");
        assert!(before[0].as_f64().is_some_and(|n| n >= 1.0), "the mounted trait is counted: {before}");
    }

    fn blocked_on_row(from: &str) -> serde_json::Value {
        let req = json!({ "trait": "Keyed", "from": from, "delivery": { "at": 0 }, "payload": { "n": 1.0, "tag": "b" }, "entityId": "rb" });
        let got = step(&stepping(step_grant(), &[req]), 0);
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool()), (Some(false), Some(false)), "the listen guard blocks it: {got}");
        got
    }

    // G-CROSS-834: a native dispatch checks a keyed row for quiet after a delivery its listen guard blocked (EXEC-STEP-1b).
    #[test]
    fn a_delivery_its_guard_blocks_on_a_keyed_row_answers_whether_the_row_is_quiet() {
        assert_eq!(blocked_on_row("waiting")["quiet"], true);
    }

    #[test]
    fn control_a_blocked_delivery_on_a_row_out_of_its_initial_state_is_not_quiet() {
        assert_eq!(blocked_on_row("got")["quiet"], false);
    }

    // G-CROSS-836: a committed step on a guest with no host answers the row as the guest's next step of it reads it,
    // which is what program/inputs { state, frames } answers, so the kernel stepping the guest mirrors the same row.
    #[test]
    fn a_committed_step_on_a_keyed_row_answers_the_row_its_next_step_reads() {
        let request = json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": { "n": 5.0, "tag": "b" }, "entityId": "rb" });
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.stepped", "@payload.value.answers.0.step"]] },
            { "from": "idle", "to": "idle", "event": "READ", "effects": [["program/inputs", { "state": "G", "frames": true, "guest": "@entity.guest", "emit": emit() }]] }
        ]), step_grant());
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let stepped = run(&kernel, "STEP")["stepped"].clone();
        assert_eq!(stepped["fired"], true, "{stepped}");
        let read = run(&kernel, "READ")["got"]["state"]["traits"].clone();
        let row = read.as_array().and_then(|all| all.iter().find(|t| t["trait"] == "Keyed" && t["entityId"] == "rb")).map(|t| t["entity"].clone());
        assert_eq!(Some(stepped["entity"].clone()), row, "the answered row is the row the guest holds: {stepped} against {read}");
        assert_eq!(stepped["entity"]["id"], "rb", "{stepped}");
    }

    #[test]
    fn a_step_answers_the_row_it_started_from_as_before() {
        let given = json!({ "trait": "Src", "from": "idle", "event": "GO", "payload": { "v": 4 }, "entity": { "n": 9 } });
        let kernel = stepping(step_grant(), &[given]);
        let got = step(&kernel, 0);
        assert_eq!(got["before"]["n"], 9.0, "{got}");
        assert_eq!(got["entity"]["n"], 5.0, "{got}");
    }

    /// A guest's client host ask made on `entity_id`'s row of `Keyed`, answered by its viewer with `{ ok: { m: 9 } }`
    /// (G-ORBITAL-CORE-179): the guest's `Keyed` rows after it, as `program/inputs { state, frames }` reads them.
    fn keyed_rows_after_answer(entity_id: Option<&str>) -> Vec<serde_json::Value> {
        let mut completion = json!({ "trait": "Keyed", "success": "GOT" });
        if let Some(row) = entity_id {
            completion["entityId"] = json!(row);
        }
        let ask = json!({ "op": "audio/clock", "args": [], "completion": completion }).to_string();
        let answer = json!({ "ok": { "m": 9 } }).to_string();
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", { "ask": ask, "answer": answer }, {}, { "guest": "@entity.guest", "emit": emit() }]] },
            { "from": "idle", "to": "idle", "event": "READ", "effects": [["program/inputs", { "state": "G", "frames": true, "guest": "@entity.guest", "emit": emit() }]] }
        ]), step_grant());
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        run(&kernel, "ASK");
        let read = run(&kernel, "READ")["got"]["state"]["traits"].clone();
        read.as_array().cloned().unwrap_or_default().into_iter().filter(|t| t["trait"] == "Keyed").collect()
    }

    #[test]
    fn a_guests_ask_made_on_a_keyed_row_is_returned_to_that_row() {
        let rows = keyed_rows_after_answer(Some("rb"));
        let row = rows.iter().find(|t| t["entityId"] == "rb").map(|t| t["entity"].clone());
        assert_eq!(row.map(|r| r["n"].clone()), Some(json!(9)), "the answer ran on the row the ask named: {rows:?}");
    }

    #[test]
    fn control_a_guests_ask_made_on_no_row_is_returned_to_the_traits_singleton() {
        let rows = keyed_rows_after_answer(None);
        assert!(rows.iter().all(|t| t["entityId"] != "rb"), "no keyed row was made: {rows:?}");
    }

    #[test]
    fn a_step_naming_no_entity_reads_the_traits_defaults_not_a_frame_the_guest_holds() {
        let bare = json!({ "trait": "Src", "from": "idle", "event": "GO", "payload": { "v": 4 } });
        let kernel = stepping(step_grant(), &[bare.clone(), bare]);
        run(&kernel, "NATIVE_GO");
        let first = step(&kernel, 0);
        let second = step(&kernel, 1);
        assert!(first["before"]["n"].is_null(), "a native dispatch's write to the guest's frame is not read: {first}");
        assert_eq!(first["before"], second["before"], "{first} {second}");
        assert_eq!(first["entity"]["n"], 5.0, "{first}");
    }

    fn entry(event: &str, payload: serde_json::Value) -> serde_json::Value {
        json!({ "trait": "Src", "from": "idle", "event": event, "payload": payload, "entry": true })
    }

    #[test]
    fn an_entry_whose_payload_breaks_its_declared_event_is_rejected_and_runs_nothing() {
        let kernel = stepping(step_grant(), &[entry("GO", json!({ "v": 4 }))]);
        let got = step(&kernel, 0);
        assert_eq!(got["rejected"], "Payload validation failed for event 'GO': who (missing, expected string)", "{got}");
        assert_eq!((got["fired"].as_bool(), got["delivered"].as_bool(), &got["emits"]), (Some(false), Some(false), &json!([])), "{got}");
    }

    #[test]
    fn control_an_entry_whose_payload_fits_runs_and_rejects_nothing() {
        let kernel = stepping(step_grant(), &[entry("GO", json!({ "v": 4, "who": "a" }))]);
        let got = step(&kernel, 0);
        assert!(got["rejected"].is_null(), "{got}");
        assert_eq!(got["fired"], true, "{got}");
    }

    #[test]
    fn control_a_step_that_is_not_an_entry_does_not_check_its_payload() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]);
        let got = step(&kernel, 0);
        assert!(got["rejected"].is_null(), "a delivery's payload is a view its listener reads through: {got}");
        assert_eq!(got["fired"], true, "{got}");
    }

    #[test]
    fn a_step_whose_emit_breaks_its_emitters_declaration_answers_rejected() {
        let kernel = stepping(step_grant(), &[request("BAD", json!({}))]);
        let got = step(&kernel, 0);
        assert_eq!(got["rejected"], "Src emitted Payload validation failed for event 'X': n (wrong-type, expected number)", "{got}");
    }

    #[test]
    fn edge_a_delivery_named_as_an_entry_is_refused() {
        let as_entry = json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": { "n": 5.0, "tag": "a" }, "entry": true });
        let kernel = stepping(step_grant(), &[as_entry]);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("a delivery is not an entry"), "{failure}");
    }

    fn watching_guest() -> serde_json::Value {
        json!({
            "name": "Watching",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "heard", "type": "string" }, { "name": "from", "type": "string" }] },
                "traits": [
                    { "name": "Src", "linkedEntity": "Cell", "emits": [{ "event": "X" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "X"]] }] } },
                    { "name": "Watcher", "linkedEntity": "Cell",
                      "listens": [{ "event": "X", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Src" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "HEARD", "effects": [["set", "@entity.heard", "@event.event"], ["set", "@entity.from", "@event.source.trait"]] }
                      ] } }
                ]
            }]
        })
    }

    // G-CROSS-940: a delivery stepped in isolation reads the event view a native delivery reads.
    #[test]
    fn a_delivery_stepped_in_isolation_reads_the_event_and_the_emitter_it_came_from() {
        let delivery = json!({ "trait": "Watcher", "from": "idle", "delivery": { "at": 0 }, "payload": {}, "emitter": "Src", "entity": {} });
        let kernel = stepping_over(watching_guest(), step_grant(), &[delivery]);
        let got = step(&kernel, 0);
        assert_eq!(got["entity"]["heard"], "X", "{got}");
        assert_eq!(got["entity"]["from"], "Src", "{got}");
    }

    fn mount_delivery(route: &str) -> serde_json::Value {
        json!({ "trait": "Seer", "from": "idle", "delivery": { "at": 0 }, "mount": { "route": route } })
    }

    #[test]
    fn a_mount_delivery_steps_with_the_routes_announcement_as_its_payload() {
        let kernel = stepping(step_grant(), &[mount_delivery("/home")]);
        let got = step(&kernel, 0);
        assert_eq!(got["delivered"], true, "{got}");
        assert_eq!(got["emits"][0]["payload"], json!({ "page": "HomePage", "route": "/home" }), "{got}");
    }

    #[test]
    fn edge_a_mount_of_a_route_that_resolves_to_no_page_delivers_nothing() {
        let kernel = stepping(step_grant(), &[mount_delivery("/nowhere")]);
        let got = step(&kernel, 0);
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool(), &got["emits"]), (Some(false), Some(false), &json!([])), "{got}");
    }

    #[test]
    fn control_a_delivery_without_mount_steps_with_the_payload_it_was_given() {
        let given = json!({ "trait": "Seer", "from": "idle", "delivery": { "at": 0 }, "payload": { "page": "Given", "route": "/given" } });
        let kernel = stepping(step_grant(), &[given]);
        let got = step(&kernel, 0);
        assert_eq!(got["emits"][0]["payload"], json!({ "page": "Given", "route": "/given" }), "{got}");
    }

    #[test]
    fn edge_a_mount_without_a_delivery_is_refused() {
        let plain = json!({ "trait": "Seer", "from": "idle", "event": "SEEN", "mount": { "route": "/home" } });
        let kernel = stepping(step_grant(), &[plain]);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("it needs `delivery`"), "{failure}");
    }

    #[test]
    fn a_keyed_row_stepped_with_no_entity_is_made_with_its_key_as_id() {
        let fresh = json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": { "n": 5.0, "tag": "b" }, "entityId": "rb" });
        let kernel = stepping(step_grant(), &[fresh]);
        let got = step(&kernel, 0);
        assert_eq!(got["before"]["id"], "rb", "a keyed row's frame carries its id, as a native keyed delivery makes it: {got}");
        assert_eq!(got["entity"]["id"], "rb", "{got}");
    }

    #[test]
    fn control_an_unkeyed_step_with_no_entity_names_no_row_id() {
        let kernel = stepping(step_grant(), &[json!({ "trait": "Src", "from": "idle", "event": "GO", "payload": { "v": 4 } })]);
        let got = step(&kernel, 0);
        assert!(got["before"]["id"].is_null(), "{got}");
    }

    #[test]
    fn a_keyed_step_that_leaves_its_row_initial_with_default_fields_answers_quiet() {
        let idle = json!({ "trait": "Keyed", "from": "waiting", "event": "NOTHING", "payload": {}, "entityId": "rq" });
        let kernel = stepping(step_grant(), &[idle]);
        let got = step(&kernel, 0);
        assert_eq!(got["quiet"], true, "EXEC-STEP-1b: the row is quiet, so the caller drops it: {got}");
    }

    #[test]
    fn control_a_keyed_step_that_moves_its_row_on_is_not_quiet() {
        let kernel = stepping(step_grant(), &[keyed_delivery(json!({ "n": 5.0, "tag": "a" }), "ra")]);
        let got = step(&kernel, 0);
        assert_eq!(got["quiet"], false, "{got}");
    }

    #[test]
    fn edge_an_unkeyed_step_answers_no_quiet() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]);
        let got = step(&kernel, 0);
        assert!(got.get("quiet").is_none(), "{got}");
    }

    #[test]
    fn a_tick_step_runs_the_tick_in_its_state_and_answers_its_row() {
        let kernel = stepping(step_grant(), &[json!({ "trait": "Src", "from": "idle", "tick": "bump" })]);
        let got = step(&kernel, 0);
        assert_eq!(got["fired"], true, "{got}");
        assert_eq!(got["entity"]["n"], 7.0, "{got}");
    }

    #[test]
    fn control_a_tick_step_outside_the_ticks_states_runs_nothing() {
        let kernel = stepping(step_grant(), &[json!({ "trait": "Src", "from": "busy", "tick": "bump" })]);
        let got = step(&kernel, 0);
        assert_eq!(got["fired"], false, "appliesTo: [idle]: {got}");
    }

    #[test]
    fn edge_a_tick_named_with_a_delivery_is_refused() {
        let both = json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "tick": "bump", "payload": {} });
        let kernel = stepping(step_grant(), &[both]);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("a tick is not a delivery"), "{failure}");
    }

    #[test]
    fn a_step_answers_what_it_painted_as_a_guest_answer_reports_it() {
        let kernel = stepping(step_grant(), &[request("SHOW", json!({}))]);
        let got = step(&kernel, 0);
        let rendered = got["rendered"].as_array().cloned().unwrap_or_default();
        assert_eq!(rendered.len(), 1, "{got}");
        assert_eq!((&rendered[0]["slot"], &rendered[0]["trait"], &rendered[0]["content"]["content"]), (&json!("main"), &json!("Src"), &json!("hi")), "{got}");
    }

    #[test]
    fn control_a_step_that_paints_nothing_answers_no_paints() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]);
        let got = step(&kernel, 0);
        assert_eq!(got["rendered"], json!([]), "{got}");
    }

    #[test]
    fn a_step_runs_no_cascade_and_leaves_the_guest_as_it_was() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]);
        let before = guest_states(&kernel);
        step(&kernel, 0);
        let after = guest_states(&kernel);
        assert_eq!(after, before, "the stepped guest is unchanged and its listener never heard X");
        assert_eq!(after["Sink"], "waiting", "{after}");
    }

    #[test]
    fn control_a_native_guest_dispatch_of_the_same_event_cascades_to_the_listener() {
        let kernel = stepping(step_grant(), &[]);
        let answered = run(&kernel, "NATIVE_GO");
        assert_eq!(answered["got"]["states"]["Sink"], "got", "{answered}");
    }

    /// An opener whose events dispatch `names` (`G.Src.<name>`) natively into the opened stepped guest `guest`.
    fn dispatching(guest: serde_json::Value, names: &[&str]) -> Arc<RuntimeKernel> {
        let mut transitions = vec![open_transition()];
        for name in names {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("D_{name}"), "effects": [
                ["program/dispatch", format!("G.Src.{name}"), {}, { "guest": "@entity.guest", "emit": emit() }]
            ] }));
        }
        let kernel = opener_granted(serde_json::Value::Array(transitions), step_grant());
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        kernel
    }

    #[test]
    fn a_hostless_guest_dispatch_persists_and_fetches_its_own_rows() {
        let kernel = dispatching(stepped_guest(), &["SAVE", "LOAD"]);
        let saved = run(&kernel, "D_SAVE")["got"].to_string();
        assert!(saved.contains("\"SAVED\"") && !saved.contains("\"UNSAVED\"") && !saved.contains("no port host"), "{saved}");
        let loaded = run(&kernel, "D_LOAD")["got"].to_string();
        assert!(loaded.contains("\"LOADED\"") && loaded.contains("\"hi\""), "the fetch reads the row the persist wrote: {loaded}");
    }

    #[test]
    fn control_a_hostless_guest_dispatch_still_refuses_an_os_ask() {
        let kernel = dispatching(stepped_guest(), &["CALL"]);
        let got = run(&kernel, "D_CALL")["got"].to_string();
        assert!(got.contains("\"UNREAD\"") && !got.contains("\"READ\""), "{got}");
    }

    #[test]
    fn control_a_hostless_guest_dispatch_refuses_a_store_bound_entity() {
        let kernel = dispatching(asking_guest("Bound"), &["ASK"]);
        let got = run(&kernel, "D_ASK")["got"].to_string();
        assert!(got.contains("ASK_FAILED") && !got.contains("\"ASKED\""), "a store-bound entity's rows are never the guest's own: {got}");
    }

    #[test]
    fn the_same_request_twice_answers_the_same() {
        let req = request("GO", json!({ "v": 4 }));
        let kernel = stepping(step_grant(), &[req.clone(), req]);
        assert_eq!(step(&kernel, 0), step(&kernel, 1));
    }

    #[test]
    fn a_failed_guard_answers_not_fired_with_the_arm_it_tried() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 0 }))]);
        let got = step(&kernel, 0);
        assert_eq!(got["fired"], false, "{got}");
        assert_eq!(got["to"], "idle", "{got}");
        assert_eq!(got["guards"], json!([{ "arm": 0, "passed": false }]), "{got}");
        assert_eq!(got["emits"], json!([]), "{got}");
    }

    fn reading(op: &str, requests: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        stepping_reading(op, stepped_guest(), step_grant(), requests, KernelConfig::new(crate::support::SCHEDULER))
    }

    fn with_want(mut req: serde_json::Value, want: serde_json::Value) -> serde_json::Value {
        req["want"] = want;
        req
    }

    #[test]
    fn a_step_asked_for_fields_answers_only_those_fields() {
        let req = with_want(request("GO", json!({ "v": 4 })), json!(["entity", "emits"]));
        let got = step(&stepping(step_grant(), &[req]), 0);
        let mut names = got.as_object().map(|fields| fields.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
        names.sort();
        assert_eq!(names, vec!["emits".to_string(), "entity".to_string()], "{got}");
        assert_eq!(got["entity"]["n"], 5, "{got}");
    }

    #[test]
    fn control_a_step_with_no_want_answers_every_field_and_each_wanted_field_matches_it() {
        let whole = step(&stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]), 0);
        assert!(["fired", "from", "to", "arm", "before", "entity", "emits", "effects", "guards", "failure", "refused", "asks", "delivered"].iter().all(|field| whole.get(field).is_some()), "{whole}");
        let narrow = step(&stepping(step_grant(), &[with_want(request("GO", json!({ "v": 4 })), json!(["entity", "emits"]))]), 0);
        assert_eq!((&narrow["entity"], &narrow["emits"]), (&whole["entity"], &whole["emits"]));
    }

    #[test]
    fn edge_a_want_naming_no_answer_field_is_refused_as_data() {
        let kernel = stepping(step_grant(), &[with_want(request("GO", json!({ "v": 4 })), json!(["entity", "nope"]))]);
        assert!(refusal(&kernel, "STEP_0").contains("`want` names `nope`"));
        let kernel = stepping(step_grant(), &[with_want(request("GO", json!({ "v": 4 })), json!("entity"))]);
        assert!(refusal(&kernel, "STEP_0").contains("`want` must be a list of text"));
    }

    #[test]
    fn guards_answers_the_arm_and_the_guards_the_step_answers() {
        for v in [4, 0] {
            let req = request("GO", json!({ "v": v }));
            let stepped = step(&stepping(step_grant(), &[req.clone()]), 0);
            let read = step(&reading("kernel/guards", &[req]), 0);
            assert_eq!((&read["guards"], &read["arm"]), (&stepped["guards"], &stepped["arm"]), "v={v}: {read} vs {stepped}");
            assert_eq!(read.as_object().map(serde_json::Map::len), Some(3), "{read}");
        }
    }

    #[test]
    fn guards_runs_no_effect_and_leaves_the_guest_as_it_was() {
        let bad = request("BAD", json!({}));
        let stepped = step(&stepping(step_grant(), &[bad.clone()]), 0);
        assert!(stepped["rejected"].is_string(), "control: the step runs the arm's emit and is refused its payload: {stepped}");
        let kernel = reading("kernel/guards", &[bad, request("GO", json!({ "v": 4 }))]);
        let before = guest_states(&kernel);
        let read = step(&kernel, 0);
        assert_eq!((read["arm"].clone(), read["failure"].clone()), (json!(0), json!(null)), "{read}");
        assert_eq!(step(&kernel, 1)["guards"], json!([{ "arm": 0, "passed": true }]));
        assert_eq!(guest_states(&kernel), before, "the guest's states are as they were");
    }

    #[test]
    fn edge_guards_refuses_a_tick_a_want_and_a_missing_grant() {
        let tick = json!({ "trait": "Src", "from": "idle", "tick": "bump", "entity": {} });
        let kernel = reading("kernel/guards", &[tick, with_want(request("GO", json!({ "v": 4 })), json!(["arm"])), request("GO", json!({}))]);
        let failure = |kernel: &RuntimeKernel| step(kernel, 0)["failure"].as_str().unwrap_or_default().to_string();
        assert!(failure(&kernel).contains("a tick has no arms"), "{}", failure(&kernel));
        assert!(run(&kernel, "STEP_1")["got"]["failure"].as_str().is_some_and(|m| m.contains("`want` is kernel/step's")));
        let ungranted = stepping_reading("kernel/guards", stepped_guest(), serde_json::Value::Null, &[request("GO", json!({}))], KernelConfig::new(crate::support::SCHEDULER));
        assert!(failure(&ungranted).contains("kernel/guards: denied"), "{}", failure(&ungranted));
    }

    fn indexed_guest() -> serde_json::Value {
        let machine = |states: serde_json::Value| json!({ "states": states, "transitions": [] });
        json!({
            "name": "Indexed",
            "typeContractVersion": 1,
            "orbitals": [
                {
                    "name": "A",
                    "entity": { "name": "Cell", "shared": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "mode", "type": "string", "intrinsic": true }, { "name": "n", "type": "number" }] },
                    "traits": [
                        { "name": "T1", "linkedEntity": "Cell", "stateMachine": machine(json!([{ "name": "idle", "isInitial": true }])) },
                        { "name": "T2", "linkedEntity": "Cell", "stateMachine": machine(json!([{ "name": "a" }, { "name": "b", "isInitial": true }])) }
                    ]
                },
                {
                    "name": "B",
                    "entity": { "name": "Plain", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "T3", "linkedEntity": "Plain", "stateMachine": machine(json!([{ "name": "go", "isInitial": true }])) }]
                }
            ]
        })
    }

    fn indexed(requests: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        stepping_reading("kernel/index", indexed_guest(), step_grant(), requests, KernelConfig::new(crate::support::SCHEDULER))
    }

    /// The pages `kernel/index` `mounts` marks `initial`, for an `indexed_guest` whose orbital B declares `pages`.
    fn initial_pages(pages: serde_json::Value) -> Vec<String> {
        let mut guest = indexed_guest();
        guest["orbitals"][1]["pages"] = pages;
        let got = step(&stepping_reading("kernel/index", guest, step_grant(), &[json!({ "want": ["mounts"] })], KernelConfig::new(crate::support::SCHEDULER)), 0);
        got["mounts"].as_array().unwrap_or_else(|| panic!("mounts: {got}")).iter().filter(|m| m["initial"] == json!(true)).map(|m| m["page"].as_str().unwrap_or_default().to_string()).collect()
    }

    #[test]
    fn index_mounts_marks_the_declared_initial_route_page() {
        let pages = json!([
            { "name": "First", "path": "/a", "traits": [{ "ref": "T3" }] },
            { "name": "Start", "path": "/b", "isInitial": true, "traits": [{ "ref": "T3" }] }
        ]);
        assert_eq!(initial_pages(pages), vec!["Start".to_string()]);
    }

    #[test]
    fn control_index_mounts_marks_the_first_route_page_when_none_is_declared_initial() {
        let pages = json!([
            { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "T3" }] },
            { "name": "First", "path": "/a", "traits": [{ "ref": "T3" }] },
            { "name": "Second", "path": "/b", "traits": [{ "ref": "T3" }] }
        ]);
        assert_eq!(initial_pages(pages), vec!["First".to_string()]);
    }

    #[test]
    fn index_answers_orbitals_initial_and_shares_of_a_two_orbital_program() {
        let got = step(&indexed(&[json!({})]), 0);
        assert_eq!(got["orbitals"], json!({ "T1": "A", "T2": "A", "T3": "B" }), "{got}");
        assert_eq!(got["initial"], json!({ "T1": "idle", "T2": "b", "T3": "go" }), "{got}");
        let shared = json!({ "key": "$shared::Cell", "intrinsic": ["mode"] });
        assert_eq!(got["shares"], json!({ "T1": shared, "T2": shared }), "{got}");
    }

    #[test]
    fn control_index_with_want_answers_only_the_fields_it_names() {
        let kernel = indexed(&[json!({ "want": ["initial"] }), json!({ "want": ["shares", "orbitals"] }), json!({ "want": ["nope"] })]);
        let narrow = step(&kernel, 0);
        assert_eq!(narrow, json!({ "initial": { "T1": "idle", "T2": "b", "T3": "go" } }));
        assert_eq!(step(&kernel, 1).as_object().map(serde_json::Map::len), Some(2));
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP_2", Value::Null).unwrap();
        let failure = format!("{:?}", outcomes.iter().find_map(|(_, hop)| hop.failure.clone()));
        assert!(failure.contains("`want` names `nope`"), "{failure}");
    }

    fn facts_guest() -> serde_json::Value {
        let states = json!([{ "name": "idle", "isInitial": true }, { "name": "done" }]);
        let arm = |from: serde_json::Value, event: &str, to: &str| json!({ "from": from, "event": event, "to": to });
        let mut guarded = arm(json!("done"), "GO", "idle");
        guarded["guard"] = json!(["=", 1, 1]);
        let mut first = arm(json!("idle"), "GO", "done");
        first["effects"] = json!([["render-ui", "main", { "type": "@trait.T2" }]]);
        let events = json!([{ "key": "GO", "payloadSchema": [{ "name": "n", "type": "number", "required": true }, { "name": "tag", "type": "string", "values": ["a", "b"] }] }]);
        json!({
            "name": "Facts",
            "typeContractVersion": 1,
            "orbitals": [
                {
                    "name": "A",
                    "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [
                        { "name": "T1", "linkedEntity": "Cell",
                          "listens": [
                              { "event": "PING", "triggers": "GO", "source": { "kind": "orbital", "orbital": "B", "trait": "T3" } },
                              { "event": "X", "source": { "kind": "trait", "trait": "T2" } }
                          ],
                          "stateMachine": { "states": states, "events": events, "transitions": [first, arm(json!(["idle", "done"]), "RESET", "idle"), guarded, arm(json!("done"), "GO", "done")] } },
                        { "name": "T2", "linkedEntity": "Cell", "listens": [{ "event": "BELL" }],
                          "stateMachine": { "states": [{ "name": "s", "isInitial": true }], "transitions": [] } }
                    ],
                    "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "T1" }] }]
                },
                {
                    "name": "B",
                    "entity": { "name": "Plain", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "T3", "linkedEntity": "Plain", "stateMachine": { "states": [{ "name": "go", "isInitial": true }], "transitions": [] } }],
                    "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "T3" }] }]
                }
            ]
        })
    }

    fn facts(requests: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        stepping_reading("kernel/index", facts_guest(), step_grant(), requests, KernelConfig::new(crate::support::SCHEDULER))
    }

    #[test]
    fn index_answers_transitions_routes_mounts_and_hosts_of_a_two_orbital_program() {
        let got = step(&facts(&[json!({ "want": ["transitions", "routes", "mounts", "hosts"] })]), 0);
        let slots = json!([{ "name": "n", "type": "number", "required": true }, { "name": "tag", "type": "string", "required": false, "values": ["a", "b"] }]);
        let row = |from: &str, event: &str, to: &str, guarded: bool, payload: serde_json::Value| json!({ "orbital": "A", "trait": "T1", "from": from, "event": event, "to": to, "guarded": guarded, "payload": payload });
        assert_eq!(
            got["transitions"],
            json!([row("idle", "GO", "done", false, slots.clone()), row("idle", "RESET", "idle", false, json!([])), row("done", "RESET", "idle", false, json!([])), row("done", "GO", "idle", true, slots.clone()), row("done", "GO", "done", false, slots)]),
            "{got}"
        );
        let route = |orbital: &str, tr: &str, at: i64, trigger: &str, event: &str, kind: &str, from_orbital: &str, from_trait: &str| {
            json!({ "orbital": orbital, "trait": tr, "at": at, "trigger": trigger, "event": event, "sourceKind": kind, "sourceOrbital": from_orbital, "sourceTrait": from_trait, "keyed": false, "guarded": false, "mapped": false })
        };
        assert_eq!(got["routes"], json!([route("A", "T1", 0, "GO", "PING", "orbital", "B", "T3"), route("A", "T1", 1, "X", "X", "trait", "A", "T2"), route("A", "T2", 0, "BELL", "BELL", "any", "", "")]), "{got}");
        assert_eq!(
            got["mounts"],
            json!([
                { "orbital": "A", "page": "Home", "path": "/", "protocol": "", "listed": ["T1"], "embedded": ["T2"], "initial": true },
                { "orbital": "B", "page": "Boot", "path": "", "protocol": "boot", "listed": ["T3"], "embedded": [], "initial": false }
            ]),
            "{got}"
        );
        assert_eq!(got["hosts"], json!([{ "trait": "T2", "chain": ["T1"] }]), "{got}");
    }

    #[test]
    fn control_index_with_one_new_field_answers_only_it_and_the_default_leaves_the_new_fields_out() {
        let kernel = facts(&[json!({ "want": ["hosts"] }), json!({})]);
        assert_eq!(step(&kernel, 0), json!({ "hosts": [{ "trait": "T2", "chain": ["T1"] }] }));
        let all = step(&kernel, 1);
        let mut keys: Vec<&str> = all.as_object().map(|fields| fields.keys().map(String::as_str).collect()).unwrap_or_default();
        keys.sort_unstable();
        assert_eq!(keys, vec!["initial", "orbitals", "shares"], "{all}");
    }

    fn owners_guest() -> serde_json::Value {
        let machine = json!({ "states": [{ "name": "s", "isInitial": true }], "transitions": [] });
        json!({
            "name": "Owners",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "A",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Prog", "linkedEntity": "Cell", "config": { "stepOwner": { "type": "string", "default": "program" } }, "stateMachine": machine },
                    { "name": "Rows", "linkedEntity": "Cell", "listens": [{ "event": "OPEN", "key": ["str/concat", "", "@payload.key"] }], "stateMachine": machine }
                ]
            }]
        })
    }

    #[test]
    fn index_owners_answers_the_declared_step_owner_and_per_of_each_trait() {
        let kernel = stepping_reading("kernel/index", owners_guest(), step_grant(), &[json!({ "want": ["owners"] })], KernelConfig::new(crate::support::SCHEDULER));
        let got = step(&kernel, 0);
        let rows = got["owners"].as_array().expect("owners rows");
        assert_eq!(rows.len(), 2, "{got}");
        assert_eq!(rows[0], json!({ "orbital": "A", "trait": "Prog", "stepOwner": "program", "per": null, "keyed": false }), "{got}");
        assert_eq!((rows[1]["trait"].as_str(), rows[1]["keyed"].as_bool(), rows[1]["stepOwner"].as_str()), (Some("Rows"), Some(true), Some("")), "{got}");
        assert_eq!(rows[1]["per"], json!(["str/concat", "", "@payload.key"]), "{got}");
    }

    #[test]
    fn control_index_without_owners_in_want_omits_it() {
        let kernel = stepping_reading("kernel/index", owners_guest(), step_grant(), &[json!({}), json!({ "want": ["hosts"] })], KernelConfig::new(crate::support::SCHEDULER));
        assert!(step(&kernel, 0).get("owners").is_none());
        assert!(step(&kernel, 1).get("owners").is_none());
    }

    fn browser_guest() -> serde_json::Value {
        let machine = json!({ "states": [{ "name": "s", "isInitial": true }], "transitions": [] });
        let trait_of = |name: &str, dispatch: Option<&str>| {
            let mut def = json!({ "name": name, "linkedEntity": "Cell", "stateMachine": machine });
            if let Some(mode) = dispatch {
                def["dispatch"] = json!(mode);
            }
            def
        };
        json!({
            "name": "Browser",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "A",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [trait_of("Shown", Some("client")), trait_of("Server", None), trait_of("BootOnly", Some("client"))],
                "pages": [
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }, { "ref": "Server" }] },
                    { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "BootOnly" }] }
                ]
            }]
        })
    }

    fn browser_read(mut open_options: serde_json::Value) -> serde_json::Value {
        open_options["integrations"] = json!("live");
        let transitions = json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", open_options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "STEP_0", "effects": [["set", "@entity.got", ["kernel/index", "@entity.guest", { "want": ["browser"] }]]] }
        ]);
        let kernel = opener_configured(transitions, step_grant(), KernelConfig::new(crate::support::SCHEDULER));
        let program: Value = from_json_value(&json!({ "program": browser_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        step(&kernel, 0)
    }

    #[test]
    fn kernel_index_browser_lists_the_client_traits_a_route_page_places() {
        let got = browser_read(json!({}));
        assert_eq!(got["browser"], json!(["Shown"]), "{got}");
    }

    #[test]
    fn control_kernel_index_browser_leaves_out_a_server_trait_on_the_same_route_page() {
        let got = browser_read(json!({}));
        assert!(got["browser"].as_array().is_some_and(|names| !names.iter().any(|name| name == "Server")), "{got}");
    }

    #[test]
    fn control_kernel_index_browser_leaves_out_a_client_trait_on_a_boot_page_only() {
        let got = browser_read(json!({}));
        assert!(!got["browser"].as_array().expect("browser list").iter().any(|name| name == "BootOnly"), "{got}");
    }

    fn sched_reading(queries: serde_json::Value) -> Arc<RuntimeKernel> {
        let mut transitions = vec![open_transition()];
        for (n, query) in queries.as_array().unwrap().iter().enumerate() {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("STEP_{n}"), "effects": [["set", "@entity.got", query]] }));
        }
        let grants = json!({ "sched": [{ "target": "introspect", "kinds": ["read"] }] });
        let kernel = opener_configured(serde_json::Value::Array(transitions), grants, KernelConfig::new(crate::support::SCHEDULER));
        let program: Value = from_json_value(&json!({ "program": owners_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        kernel
    }

    #[test]
    fn sched_reads_with_a_guest_option_answer_that_guests_kernel() {
        let kernel = sched_reading(json!([["sched/queues"], ["sched/queues", { "guest": "@entity.guest" }], ["sched/units", { "guest": "@entity.guest" }], ["sched/queues", { "guest": "no-such" }]]));
        let own = step(&kernel, 0);
        let guest = step(&kernel, 1);
        assert_eq!(guest[0]["queue"], "here", "{guest}");
        assert!(own.is_array() && guest.is_array(), "{own} {guest}");
        assert_eq!(step(&kernel, 2)["perTurn"], 64);
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP_3", Value::Null).unwrap();
        let failure = format!("{:?}", outcomes.iter().find_map(|(_, hop)| hop.failure.clone()));
        assert!(failure.contains("no open guest 'no-such'"), "{failure}");
    }

    #[test]
    fn control_sched_reads_without_options_answer_the_asking_kernel() {
        let kernel = sched_reading(json!([["sched/queues"], ["sched/queues", { "guest": "self" }]]));
        let (own, named) = (step(&kernel, 0), step(&kernel, 1));
        assert_eq!(own[0]["queue"], "here", "{own}");
        // The slots after it are the whole process's, so another kernel's work moves them between the two reads.
        assert_eq!(own[0], named[0]);
    }

    fn delivery(payload: serde_json::Value) -> serde_json::Value {
        json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": payload, "entity": {} })
    }

    fn keyed_delivery(payload: serde_json::Value, row: &str) -> serde_json::Value {
        json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": payload, "entity": {}, "entityId": row })
    }

    #[test]
    fn a_keyed_delivery_naming_no_row_answers_the_key_and_runs_nothing() {
        let kernel = stepping(step_grant(), &[delivery(json!({ "n": 5, "tag": "a" }))]);
        let got = step(&kernel, 0);
        assert_eq!((got["keyRequired"].as_bool(), got["key"].as_str(), got["fired"].as_bool()), (Some(true), Some("ra"), Some(false)), "{got}");
        assert_eq!(got["delivered"], false, "{got}");
    }

    #[test]
    fn edge_a_keyed_delivery_naming_another_row_than_its_key_is_refused() {
        let kernel = stepping(step_grant(), &[keyed_delivery(json!({ "n": 5, "tag": "a" }), "rb")]);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("ra") && failure.contains("rb"), "{failure}");
    }

    #[test]
    fn a_delivery_runs_the_listens_guard_key_and_mapping_then_fires_its_trigger() {
        let kernel = stepping(step_grant(), &[keyed_delivery(json!({ "n": 5, "tag": "a" }), "ra")]);
        let got = step(&kernel, 0);
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool()), (Some(true), Some(true)), "{got}");
        assert_eq!(got["key"], "ra", "the per key names the row: {got}");
        assert_eq!(got["entity"]["n"], 50.0, "the with mapping fed the trigger: {got}");
        assert_eq!(got["to"], "got", "{got}");
    }

    #[test]
    fn control_a_delivery_whose_when_guard_fails_is_not_delivered_and_runs_nothing() {
        let kernel = stepping(step_grant(), &[delivery(json!({ "n": 2, "tag": "a" }))]);
        let got = step(&kernel, 0);
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool()), (Some(false), Some(false)), "{got}");
        assert_eq!(got["to"], "waiting", "{got}");
    }

    #[test]
    fn edge_a_delivery_whose_per_key_is_not_a_string_is_refused_with_the_reason() {
        let kernel = stepping(step_grant(), &[delivery(json!({ "n": 5, "tag": ["x"] }))]);
        let got = step(&kernel, 0);
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool()), (Some(false), Some(false)), "{got}");
        assert!(got["keyRefused"].as_str().is_some_and(|reason| reason.contains("per")), "{got}");
    }

    #[test]
    fn a_refused_key_whose_emitter_hears_no_delivery_rejected_refuses_the_dispatch_as_native_does() {
        let refused = json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": { "n": 5, "tag": ["x"] }, "emitter": "Src" });
        let kernel = stepping(step_grant(), &[refused]);
        let got = step(&kernel, 0);
        let text = got["rejected"].as_str().unwrap_or_default();
        assert!(text.starts_with("delivery of 'GOT' to Keyed refused (key-invalid, envelope ") && text.ends_with("no trait listens for DELIVERY_REJECTED"), "{got}");
        assert_eq!(got["delivered"], false, "{got}");
    }

    #[test]
    fn edge_an_emitter_on_a_step_that_is_not_a_delivery_is_refused() {
        let plain = json!({ "trait": "Src", "from": "idle", "event": "GO", "payload": { "v": 4 }, "emitter": "Src" });
        let kernel = stepping(step_grant(), &[plain]);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("it needs `delivery`"), "{failure}");
    }

    #[test]
    fn control_a_plain_step_reports_no_delivery() {
        let kernel = stepping(step_grant(), &[request("GO", json!({ "v": 4 }))]);
        let got = step(&kernel, 0);
        assert_eq!((got["delivered"].as_bool(), got["key"].is_null()), (Some(true), true), "{got}");
    }

    #[test]
    fn a_persist_runs_in_the_guests_own_rows_and_its_success_emit_is_answered() {
        let kernel = stepping(step_grant(), &[request("SAVE", json!({})), request("LOAD", json!({}))]);
        let saved = step(&kernel, 0);
        assert_eq!((saved["fired"].as_bool(), saved["refused"].is_null()), (Some(true), true), "{saved}");
        assert!(saved["emits"].as_array().unwrap().iter().any(|e| e["event"] == "SAVED" && e["completion"] == true), "a completion is marked, so the .lolo kernel never collapses it (EXEC-QUEUE-4): {saved}");
        let loaded = step(&kernel, 1);
        let rows = loaded["emits"].as_array().unwrap().iter().find(|e| e["event"] == "LOADED").cloned().unwrap_or_default();
        assert!(rows.to_string().contains("\"hi\""), "the fetch reads the row the persist wrote: {loaded}");
    }

    #[test]
    fn control_an_os_ask_on_a_guest_with_no_host_fails_in_place_as_a_native_dispatch_into_it_does() {
        let kernel = stepping(step_grant(), &[request("CALL", json!({}))]);
        let got = step(&kernel, 0);
        assert_eq!((got["fired"].as_bool(), got["refused"].is_null()), (Some(true), true), "{got}");
        assert!(got["emits"].as_array().unwrap().iter().any(|e| e["event"] == "UNREAD"), "the failure route fired: {got}");
    }

    fn os_effect_step(os_effect: serde_json::Value) -> serde_json::Value {
        let mut guest = stepped_guest();
        guest["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({
            "from": "idle", "to": "idle", "event": "OSCALL", "effects": [os_effect]
        }));
        let kernel = stepping_over(guest, step_grant(), &[request("OSCALL", json!({}))]);
        step(&kernel, 0)
    }

    #[test]
    fn kernel_step_leaves_a_deferring_os_effect_unmarked_since_the_dot_lolo_kernel_defers_nothing_itself() {
        let got = os_effect_step(json!(["os/read-file", "/etc/hosts", { "emit": { "success": "READ", "failure": "UNREAD" } }]));
        assert!(got["effects"][0].is_object() && got["effects"][0].get("defers").is_none(), "{got}");
    }

    #[test]
    fn control_kernel_step_leaves_an_inline_os_effect_unmarked() {
        let got = os_effect_step(json!(["os/cwd", { "emit": { "success": "READ", "failure": "UNREAD" } }]));
        assert!(got["effects"][0].is_object() && got["effects"][0].get("defers").is_none(), "{got}");
    }

    #[test]
    fn a_kv_get_on_a_guest_with_no_host_ends_on_its_failure_route_as_a_native_dispatch_into_it_does() {
        let got = os_effect_step(json!(["kv/get", "s", "k", { "emit": { "success": "READ", "failure": "UNREAD" } }]));
        assert!(got["emits"].as_array().unwrap().iter().any(|e| e["event"] == "UNREAD"), "{got}");
    }

    #[test]
    fn without_the_kernel_guest_step_grant_a_step_is_refused() {
        let kernel = stepping(json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }] }), &[request("GO", json!({ "v": 4 }))]);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("kernel/step") && failure.contains("step"), "{failure}");
    }

    #[test]
    fn edge_a_step_on_an_unknown_guest_is_refused_by_name() {
        let kernel = stepping(step_grant(), &[]);
        let failure = refusal(&kernel, "STRAY");
        assert!(failure.contains("no-such-guest"), "{failure}");
    }

    #[test]
    fn a_dry_step_never_commits_and_names_kernel_commit_when_asked_to() {
        let mut committing = request("GO", json!({ "v": 4 }));
        committing["commit"] = json!(true);
        let mut in_a_leg = request("GO", json!({ "v": 4 }));
        in_a_leg["leg"] = json!("leg-1");
        // Report: Enforce refuses `commit`/`leg` at load; the subject is kernel/step refusing them at run time.
        let report = KernelConfig { load_check: orbital_core_runtime::config::LoadCheck::Report, ..KernelConfig::new(crate::support::SCHEDULER) };
        let kernel = stepping_configured(stepped_guest(), step_grant(), &[committing, in_a_leg, request("GO", json!({ "v": 4 }))], report);
        let failure = refusal(&kernel, "STEP_0");
        assert!(failure.contains("kernel/step: unsupported option \"commit\""), "the table declares no `commit`: {failure}");
        let failure = refusal(&kernel, "STEP_1");
        assert!(failure.contains("`leg` is kernel/commit's") && failure.contains("step it with kernel/commit"), "{failure}");
        let got = step(&kernel, 2);
        assert_eq!((got["delivered"].as_bool(), got["failure"].is_null()), (Some(true), true), "control: a plain dry step runs: {got}");
        assert_eq!(guest_states(&kernel)["Src"], "idle", "the dry step left the guest as it was");
    }

    fn entered_guest() -> serde_json::Value {
        let lifecycle = |name: &str, entity: &str| {
            json!({ "name": name, "linkedEntity": entity,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "WRITE", "effects": [["set", "@entity.n", 9]] }
                    ] } })
        };
        let fields = json!([{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 5 }, { "name": "tag", "type": "string", "default": "t" }]);
        json!({
            "name": "Entered",
            "typeContractVersion": 1,
            "orbitals": [
                { "name": "Docs",
                  "entity": { "name": "Doc", "shared": true, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "docs", "fields": fields },
                  "traits": [lifecycle("Quiet", "Doc")] },
                { "name": "Cells",
                  "entity": { "name": "Cell", "persistence": "runtime", "fields": fields },
                  "traits": [lifecycle("Marker", "Cell")] },
                { "name": "Slates",
                  "entity": { "name": "Slate", "shared": true, "persistence": "runtime", "fields": fields },
                  "traits": [lifecycle("Keeper", "Slate")] }
            ]
        })
    }

    fn kept(trait_name: &str, event: &str, entry: bool) -> serde_json::Value {
        json!({ "trait": trait_name, "from": "idle", "event": event, "payload": {}, "entry": entry })
    }

    /// A kernel with the entered guest open, whose `STEP_<n>` commits `requests[n]` and keeps the answer in `stepped_<n>`.
    fn committing_kernel(requests: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        let mut transitions = vec![open_transition()];
        for (n, req) in requests.iter().enumerate() {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("STEP_{n}"), "effects": [
                ["kernel/submit", "@entity.guest", [{ "commit": req }], { "emit": { "success": format!("KEPT_{n}"), "failure": "REFUSED" } }]
            ] }));
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("KEPT_{n}"), "effects": [
                ["set", format!("@entity.stepped_{n}"), "@payload.value.answers.0.step"]
            ] }));
        }
        let kernel = opener_granted(serde_json::Value::Array(transitions), step_grant());
        let program: Value = from_json_value(&json!({ "program": entered_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    fn committed(kernel: &RuntimeKernel, n: usize) -> serde_json::Value {
        let answer = run(kernel, &format!("STEP_{n}"));
        assert!(answer["refused"].is_null(), "the commit ran: {answer}");
        answer[format!("stepped_{n}")].clone()
    }

    fn submit_grants() -> serde_json::Value {
        json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }, { "target": "queue", "kinds": ["reorder"] }] })
    }

    /// A kernel with the entered guest open, whose `SUBMIT` runs `commands` as one `kernel/submit` and keeps the answer in
    /// `submitted`; `STEP_<n>` commits `probes[n]` on its own.
    fn submitting_kernel(commands: serde_json::Value, probes: &[serde_json::Value]) -> Arc<RuntimeKernel> {
        let mut transitions = vec![open_transition()];
        transitions.push(json!({ "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [
            ["kernel/submit", "@entity.guest", commands, { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]
        ] }));
        transitions.push(json!({ "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.submitted", "@payload.value"]] }));
        for (n, req) in probes.iter().enumerate() {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("STEP_{n}"), "effects": [
                ["kernel/submit", "@entity.guest", [{ "commit": req }], { "emit": { "success": format!("KEPT_{n}"), "failure": "REFUSED" } }]
            ] }));
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("KEPT_{n}"), "effects": [["set", format!("@entity.stepped_{n}"), "@payload.value.answers.0.step"]] }));
        }
        let kernel = opener_granted(serde_json::Value::Array(transitions), submit_grants());
        let program: Value = from_json_value(&json!({ "program": entered_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    #[test]
    fn submit_n_commits_leave_the_guest_as_n_single_commits() {
        let requests = [kept("Marker", "WRITE", false), kept("Marker", "INIT", false)];
        let control = committing_kernel(&requests);
        let singles = [committed(&control, 0), committed(&control, 1)];
        let kernel = submitting_kernel(json!(requests.iter().map(|request| json!({ "commit": request })).collect::<Vec<_>>()), &[]);
        let got = run(&kernel, "SUBMIT");
        assert!(got["refused"].is_null(), "{got}");
        let submitted = &got["submitted"];
        assert_eq!(submitted["failed"], serde_json::Value::Null, "{submitted}");
        assert_eq!(submitted["answers"], json!([{ "step": singles[0] }, { "step": singles[1] }]), "one answer per command, each the single commit's");
        assert_eq!(singles[1]["before"]["n"], 9.0, "control: the second commit saw the first's write");
    }

    #[test]
    fn submit_a_failing_middle_command_stops_the_list_and_skips_the_rest() {
        let probe = kept("Marker", "INIT", false);
        let missing_event = json!({ "trait": "Marker", "from": "idle" });
        let kernel = submitting_kernel(
            json!([{ "commit": kept("Quiet", "INIT", false) }, { "commit": missing_event }, { "commit": kept("Marker", "WRITE", false) }]),
            &[probe],
        );
        let got = run(&kernel, "SUBMIT");
        let submitted = &got["submitted"];
        assert_eq!(submitted["failed"], 1, "{submitted}");
        let answers = submitted["answers"].as_array().expect("a list of answers");
        assert!(answers[0]["step"]["fired"] == true, "{submitted}");
        assert!(answers[1]["failure"].as_str().is_some_and(|reason| reason.contains("event")), "{submitted}");
        assert_eq!(answers[2], "skipped", "{submitted}");
        let after = committed(&kernel, 0);
        assert_eq!(after["before"]["n"], 5.0, "the skipped WRITE never ran: {after}");
    }

    /// A kernel with the entered guest open, whose `SEAL` runs the commands its payload carries as one `kernel/submit` and
    /// keeps the answer in `submitted`; `STEP_0` commits a Marker WRITE and `STEP_1` a Marker INIT that reads the frame.
    fn sealing_kernel() -> Arc<RuntimeKernel> {
        let mut transitions = vec![open_transition()];
        transitions.push(json!({ "from": "idle", "to": "idle", "event": "SEAL", "effects": [
            ["kernel/submit", "@entity.guest", "@payload.commands", { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]
        ] }));
        transitions.push(json!({ "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.submitted", "@payload.value"]] }));
        for (n, request) in [kept("Marker", "WRITE", false), kept("Marker", "INIT", false)].iter().enumerate() {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("STEP_{n}"), "effects": [
                ["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": format!("KEPT_{n}"), "failure": "REFUSED" } }]
            ] }));
            transitions.push(json!({ "from": "idle", "to": "idle", "event": format!("KEPT_{n}"), "effects": [["set", format!("@entity.stepped_{n}"), "@payload.value.answers.0.step"]] }));
        }
        let kernel = opener_granted(serde_json::Value::Array(transitions), submit_grants());
        let program: Value = from_json_value(&json!({ "program": entered_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    fn seal(kernel: &RuntimeKernel, commands: serde_json::Value) -> serde_json::Value {
        let payload: Value = from_json_value(&json!({ "commands": commands })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "SEAL", payload).unwrap();
        let got = entity(kernel);
        assert!(got["refused"].is_null(), "{got}");
        got["submitted"].clone()
    }

    fn snapshot_of(kernel: &RuntimeKernel) -> String {
        let answer = seal(kernel, json!([{ "snapshot": true }]));
        answer["answers"][0]["snapshot"].as_str().unwrap_or_else(|| panic!("no snapshot handle: {answer}")).to_string()
    }

    #[test]
    fn submit_hold_mail_on_self_holds_the_asking_kernels_posted_mail() {
        let transitions = json!([{ "from": "idle", "to": "idle", "event": "HOLD", "effects": [
            ["kernel/submit", "self", [{ "hold-mail": true }], { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]
        ] }, { "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.submitted", "@payload.value"]] }]);
        let own = opener_granted(transitions, submit_grants());
        assert!(!own.holds_mail_for_opener(), "a kernel holds no posted mail until asked");
        crate::support::door::run(&own.program_turn(), "Opener", None, "HOLD", Value::Null).unwrap();
        assert_eq!(entity(&own)["submitted"]["failed"], serde_json::Value::Null, "{}", entity(&own));
        assert!(own.holds_mail_for_opener(), "{}", entity(&own));
    }

    #[test]
    fn control_submit_hold_mail_takes_only_true() {
        let kernel = sealing_kernel();
        let answer = seal(&kernel, json!([{ "hold-mail": false }]));
        assert_eq!(answer["failed"], 0, "{answer}");
        assert!(!kernel.holds_mail_for_opener());
    }

    #[test]
    fn submit_snapshot_then_restore_puts_back_the_frame_a_later_commit_wrote() {
        let kernel = sealing_kernel();
        let id = snapshot_of(&kernel);
        assert_eq!(committed(&kernel, 0)["entity"]["n"], 9.0);
        assert_eq!(committed(&kernel, 1)["before"]["n"], 9.0, "the write is visible before the restore");
        let restored = seal(&kernel, json!([{ "restore": { "snapshot": id } }]));
        assert_eq!(restored["failed"], serde_json::Value::Null, "{restored}");
        assert_eq!(committed(&kernel, 1)["before"]["n"], 5.0, "the step reads the frame the snapshot sealed");
    }

    #[test]
    fn submit_snapshot_control_without_a_restore_the_write_stays_visible() {
        let kernel = sealing_kernel();
        let _ = snapshot_of(&kernel);
        committed(&kernel, 0);
        assert_eq!(committed(&kernel, 1)["before"]["n"], 9.0);
    }

    #[test]
    fn submit_snapshot_restore_after_drop_is_refused() {
        let kernel = sealing_kernel();
        let id = snapshot_of(&kernel);
        let dropped = seal(&kernel, json!([{ "drop-snapshot": { "snapshot": id } }]));
        assert_eq!(dropped["failed"], serde_json::Value::Null, "{dropped}");
        committed(&kernel, 0);
        let restored = seal(&kernel, json!([{ "restore": { "snapshot": id } }]));
        assert_eq!(restored["failed"], 0, "{restored}");
        assert!(restored["answers"][0]["failure"].as_str().is_some_and(|reason| reason.contains("no snapshot")), "{restored}");
        assert_eq!(committed(&kernel, 1)["before"]["n"], 9.0, "a refused restore changed nothing");
    }

    #[test]
    fn submit_snapshot_is_counted_in_held_bytes_until_it_is_dropped() {
        let kernel = sealing_kernel();
        committed(&kernel, 0);
        let before = kernel.held_bytes().unwrap().guests;
        let id = snapshot_of(&kernel);
        let sealed = kernel.held_bytes().unwrap().guests;
        assert!(sealed > before, "a snapshot is held: {before} -> {sealed}");
        seal(&kernel, json!([{ "drop-snapshot": { "snapshot": id } }]));
        assert!(kernel.held_bytes().unwrap().guests < sealed, "a dropped snapshot is freed");
    }

    #[test]
    fn control_submit_without_a_failure_answers_no_failed_index() {
        let kernel = submitting_kernel(json!([{ "commit": kept("Quiet", "INIT", false) }]), &[]);
        let got = run(&kernel, "SUBMIT");
        assert_eq!(got["submitted"]["failed"], serde_json::Value::Null, "{got}");
    }

    #[test]
    fn a_committed_step_that_writes_nothing_on_a_persistent_shared_entity_answers_the_declared_defaults() {
        let kernel = committing_kernel(&[kept("Quiet", "INIT", true)]);
        let got = committed(&kernel, 0);
        assert_eq!(got["fired"], true, "{got}");
        assert_eq!((got["entity"]["n"].as_f64(), got["entity"]["tag"].as_str()), (Some(5.0), Some("t")), "{got}");
    }

    #[test]
    fn control_a_committed_step_that_writes_nothing_on_a_runtime_entity_answers_the_declared_defaults() {
        let kernel = committing_kernel(&[kept("Marker", "INIT", true)]);
        let got = committed(&kernel, 0);
        assert_eq!((got["entity"]["n"].as_f64(), got["entity"]["tag"].as_str()), (Some(5.0), Some("t")), "{got}");
    }

    #[test]
    fn a_mount_entry_seed_forgets_what_the_trait_wrote_to_its_own_entity() {
        let kernel = committing_kernel(&[kept("Marker", "WRITE", false), kept("Marker", "INIT", true)]);
        assert_eq!(committed(&kernel, 0)["entity"]["n"], 9.0);
        let got = committed(&kernel, 1);
        assert_eq!(got["before"]["n"], 5.0, "the write to the trait's own frame is gone on entry: {got}");
    }

    #[test]
    fn control_a_mount_entry_seed_keeps_what_was_written_to_a_shared_entitys_frame() {
        let kernel = committing_kernel(&[kept("Keeper", "WRITE", false), kept("Keeper", "INIT", true)]);
        assert_eq!(committed(&kernel, 0)["entity"]["n"], 9.0);
        let got = committed(&kernel, 1);
        assert_eq!(got["before"]["n"], 9.0, "a shared entity's frame outlasts a mount entry: {got}");
    }

    #[test]
    fn control_a_lifecycle_step_that_is_not_an_entry_keeps_what_the_trait_wrote() {
        let kernel = committing_kernel(&[kept("Marker", "WRITE", false), kept("Marker", "INIT", false)]);
        assert_eq!(committed(&kernel, 0)["entity"]["n"], 9.0);
        let got = committed(&kernel, 1);
        assert_eq!(got["before"]["n"], 9.0, "only an entry starts the trait from the top: {got}");
    }

    /// An opener holding the stepped guest opened with `mount: false` (no route mount, so no page recorded), whose `MOUNT`
    /// runs `kernel/submit` `mount` of `/home` and whose `TREE` reads `program/self mounted` of the guest.
    fn unmounted_guest_kernel() -> Arc<RuntimeKernel> {
        let kernel = opener_granted(
            json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "mount": false, "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "MOUNT", "effects": [
                    ["kernel/submit", "@entity.guest", [{ "mount": { "route": "/home" } }], { "emit": { "success": "ANSWERED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "TREE", "effects": [
                    ["program/self", { "mounted": true, "guest": "@entity.guest", "emit": { "success": "TREED", "failure": "TREE_REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "TREED", "effects": [["set", "@entity.tree", "@payload.value"]] },
                { "from": "idle", "to": "idle", "event": "TREE_REFUSED", "effects": [["set", "@entity.tree_refused", "@payload"]] }
            ]),
            step_grant(),
        );
        let program: Value = from_json_value(&json!({ "program": stepped_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    #[test]
    fn kernel_submit_mount_records_the_route_page_for_program_self_mounted() {
        let kernel = unmounted_guest_kernel();
        let minted = run(&kernel, "MOUNT");
        assert!(minted["refused"].is_null(), "{minted}");
        let after = run(&kernel, "TREE");
        assert!(after["tree_refused"].is_null(), "{after}");
        assert_eq!(after["tree"]["page"], "HomePage", "{after}");
    }

    #[test]
    fn control_without_a_mount_program_self_mounted_still_fails() {
        let kernel = unmounted_guest_kernel();
        let after = run(&kernel, "TREE");
        assert!(after["tree_refused"].to_string().contains("opened no page"), "{after}");
    }
}

// program/tick { guest } (owner ruling 2026-11-20): one tick pass of a guest with no host of its own, on the asking
// step's clock, answered once.
mod guest_tick {
    use super::*;

    fn ticking_guest() -> serde_json::Value {
        ticking_guest_over("runtime", json!([]))
    }

    /// Ticker over a `persistence` Cell, its boot INIT running `init`.
    fn ticking_guest_over(persistence: &str, init: serde_json::Value) -> serde_json::Value {
        json!({
            "name": "Ticking",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": persistence, "collection": "cells", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
                "traits": [{ "name": "Ticker", "linkedEntity": "Cell",
                    "ticks": [{ "name": "bump", "interval": "frame", "background": true, "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": init }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Ticker" }] }]
            }]
        })
    }

    fn ticking(tick_options: serde_json::Value) -> Arc<RuntimeKernel> {
        ticking_with(tick_options, ticking_guest())
    }

    fn ticking_with(tick_options: serde_json::Value, guest: serde_json::Value) -> Arc<RuntimeKernel> {
        let kernel = opener(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "TICK", "effects": [["program/tick", tick_options]] },
        ]));
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    fn ran(kernel: &RuntimeKernel) -> serde_json::Value {
        run(kernel, "TICK")["got"]["ran"].clone()
    }

    #[test]
    fn a_tick_pass_of_a_guest_with_no_host_runs_its_due_ticks_and_answers_them() {
        let kernel = ticking(json!({ "guest": "@entity.guest", "emit": emit() }));
        let passes = [ran(&kernel), ran(&kernel)];
        assert!(
            passes.iter().any(|ran| ran == &json!([{ "trait": "Ticker", "tick": "bump", "rows": [""] }])),
            "a pass runs the guest's due tick: {passes:?}"
        );
        assert!(entity(&kernel)["refused"].is_null(), "{}", entity(&kernel));
    }

    #[test]
    fn a_tick_pass_of_a_guest_names_the_rows_each_tick_covered() {
        let guest = ticking_guest_over("runtime", json!([["persist", "create", "Cell", { "n": 1 }], ["persist", "create", "Cell", { "n": 2 }]]));
        let kernel = ticking_with(json!({ "guest": "@entity.guest", "emit": emit() }), guest);
        let passes = [ran(&kernel), ran(&kernel)];
        let covered = passes.iter().find_map(|ran| ran[0]["rows"].as_array().cloned()).unwrap_or_else(|| panic!("a pass ran the tick: {passes:?} {}", entity(&kernel)));
        assert_eq!(covered.len(), 2, "one row per Cell: {passes:?}");
        assert!(covered.iter().all(|row| row.as_str().is_some_and(|id| !id.is_empty())), "each row is named by its id: {covered:?}");
    }

    /// The `BEAT` a tick pass answered, of a tick no session asked for, over a `Cell` no client reads; `field` types
    /// its payload and `payload` is what it carries.
    fn beaten(field: serde_json::Value, payload: serde_json::Value) -> serde_json::Value {
        let mut guest = ticking_guest();
        let orbital = &mut guest["orbitals"][0];
        orbital["entity"]["access_waivers"] = json!({ "read_server": "read by the server's traits" });
        orbital["traits"][0]["ticks"][0]["effects"] = json!([["emit", "BEAT", payload]]);
        orbital["traits"][0]["emits"] = json!([{ "event": "BEAT", "scope": "external", "payloadSchema": [field] }]);
        let kernel = ticking_with(json!({ "guest": "@entity.guest", "emit": emit() }), guest);
        for _ in 0..3 {
            let got = run(&kernel, "TICK")["got"].clone();
            if got["ran"].as_array().is_some_and(|ran| !ran.is_empty()) {
                let beat = got["emitted"].as_array().and_then(|all| all.iter().find(|one| one["event"] == "BEAT"));
                return beat.cloned().unwrap_or_else(|| panic!("the pass answers no BEAT: {got}"));
            }
        }
        panic!("no pass ran the tick: {}", entity(&kernel));
    }

    /// EXEC-FETCH-8: an event with no row is withheld by no policy of its emitter.
    #[test]
    fn a_tick_pass_answers_a_row_less_event_of_a_closed_emitter() {
        let beat = beaten(json!({ "name": "text", "type": "string" }), json!({ "text": "beat" }));
        assert_eq!(beat["payload"]["text"], "beat", "{beat}");
    }

    #[test]
    fn control_a_tick_pass_answers_a_closed_row_emptied() {
        let beat = beaten(json!({ "name": "one", "type": "object", "entity": "Cell" }), json!({ "one": { "id": "c1", "n": 1 } }));
        assert!(beat["payload"].get("one").is_none_or(serde_json::Value::is_null), "{beat}");
    }

    #[test]
    fn edge_a_tick_pass_of_a_guest_that_is_not_open_is_refused_by_name() {
        let kernel = ticking(json!({ "guest": "no-such-guest", "emit": emit() }));
        let refused = run(&kernel, "TICK")["refused"].to_string();
        assert!(refused.contains("no-such-guest"), "{refused}");
    }
}

// kernel/step on a hosted guest (owner ruling 2026-11-20): the guest's host runs the one step, its I/O answered as the
// host answers a dispatch's, and kernel/step answers what that step did.
mod hosted_step {
    use super::*;
    use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};
    use orbital_core_runtime::resumable::{DispatchOutcomes, IoAnswer, IoReply, IoRequest, Progress};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ReadingHost {
        kernel: Arc<RuntimeKernel>,
        reads: Arc<AtomicUsize>,
        /// `Some`: a handed step is posted to the guest's mailbox, behind this event when one is named. `None`: run here.
        interposed: Option<Option<(&'static str, &'static str)>>,
        /// How a handed step is run when its tail is what is tested.
        tail: Option<Tail>,
    }

    #[derive(Clone)]
    enum Tail {
        /// Posted as tab1's message; `Label`'s state is read when the step's run has landed, before the host answers.
        Session(Arc<std::sync::Mutex<Option<String>>>),
        /// Posted with a `Label.PEEK` queued right behind it; PEEK's own answer is sent here.
        Behind(std::sync::mpsc::Sender<Result<(), String>>),
        /// Run here up to its first ask, then dropped.
        Abandon,
        /// As `Abandon`, and the host never reports.
        Dropped,
        /// Posted; once it lands, answered with what the host says: `Some` its own failure.
        Ran(Option<&'static str>),
    }

    impl GuestHost for ReadingHost {
        fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg")))
        }
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
            self.kernel.register_schema(schema).map_err(|e| e.to_string())
        }
        fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
            Ok(Default::default())
        }
        fn drive_by_lolo(&self) -> Result<(), String> {
            Ok(())
        }
        fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host delivers no inbound hook")))
        }
        fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
            done(Err("this guest's host opens no .lolo leg".to_string()))
        }
        fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
            let orbital_core_runtime::kernel::guest_hosting::GuestStepLater { trait_name, row, event, payload, tick, frame, done, .. } = ask;
            if let Some(tail) = self.tail.clone() {
                use orbital_core_runtime::kernel::viewer_dispatch::{event_start, isolated_step_start, PostTo, ViewerDispatch};
                match tail {
                    Tail::Session(seen) => {
                        // The poster's session picks the mailbox; the client id alone would post to the program's.
                        let turn = self.kernel.host_turn(Some("tab1"));
                        let start = isolated_step_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, tick.map(str::to_string), frame);
                        let kernel = Arc::clone(&self.kernel);
                        turn.post_dispatch(ViewerDispatch::new(Some("tab1".to_string()), None, start), PostTo::Viewer).when_ready(move |landed| {
                            *seen.lock().unwrap() = Some(kernel.host_turn(Some("tab1")).snapshot_trait("Label", None).state.to_string());
                            done(landed.map_err(|e| e.to_string()))
                        });
                    }
                    Tail::Behind(peeked) => {
                        let turn = self.kernel.program_turn();
                        let post = |start| turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Guest { calls_back: false });
                        let start = isolated_step_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, tick.map(str::to_string), frame);
                        let stepped = post(start);
                        post(event_start("Label".to_string(), None, "PEEK".to_string(), Value::Null, None, None, None))
                            .when_ready(move |landed| drop(peeked.send(landed.map(|_| ()).map_err(|e| e.to_string()))));
                        stepped.when_ready(move |landed| done(landed.map_err(|e| e.to_string())));
                    }
                    Tail::Ran(failure) => {
                        // As the Rust shell's guest host runs a step: posted, then its own work on what landed
                        // (`join_leg`), which may fail a run that succeeded.
                        let turn = self.kernel.program_turn();
                        let start = isolated_step_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, tick.map(str::to_string), frame);
                        turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Guest { calls_back: false }).when_ready(move |landed| {
                            done(landed.map_err(|e| e.to_string()).and_then(|outcomes| match failure {
                                Some(why) => Err(why.to_string()),
                                None => Ok(outcomes),
                            }))
                        });
                    }
                    Tail::Abandon => {
                        let parked = self.kernel.program_turn().start_isolated_step(trait_name, row, event, payload, tick, frame);
                        assert!(matches!(parked, Ok(Progress::Await { .. })), "the step parks on its read");
                        drop(parked);
                        done(Err("the host abandoned the step".to_string()));
                    }
                    Tail::Dropped => {
                        let parked = self.kernel.program_turn().start_isolated_step(trait_name, row, event, payload, tick, frame);
                        assert!(matches!(parked, Ok(Progress::Await { .. })), "the step parks on its read");
                        drop(parked);
                        drop(done);
                    }
                }
                return;
            }
            if let Some(before) = self.interposed {
                use orbital_core_runtime::kernel::viewer_dispatch::{event_start, isolated_step_start, PostTo, ViewerDispatch};
                let turn = self.kernel.program_turn();
                let post = |start| turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Guest { calls_back: false });
                if let Some((moved, event_in)) = before {
                    post(event_start(moved.to_string(), None, event_in.to_string(), Value::Null, None, None, None)).when_ready(|_| {});
                }
                let start = isolated_step_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, tick.map(str::to_string), frame);
                return post(start).when_ready(move |landed| done(landed.map_err(|e| e.to_string())));
            }
            done((|| -> Result<DispatchOutcomes, String> {
                let mut progress = self.kernel.program_turn().start_isolated_step(trait_name, row, event, payload, tick, frame).map_err(|e| format!("{e:?}"))?;
                loop {
                    match progress {
                        Progress::Done(outcomes) => return Ok(outcomes),
                        Progress::Await { continuation, requests } => {
                            let replies = requests
                                .iter()
                                .map(|pending| IoReply {
                                    id: pending.id,
                                    answer: match &pending.request {
                                        IoRequest::Os { .. } => {
                                            self.reads.fetch_add(1, Ordering::SeqCst);
                                            IoAnswer::Os(Ok(Value::object(orbital_core_base::value::ValueMap::from_iter([("data".into(), Value::bytes(b"hello".to_vec()))])).into()))
                                        }
                                        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                                        other => panic!("the guest asks for {other:?}"),
                                    },
                                })
                                .collect();
                            progress = self.kernel.resume(continuation, replies).map_err(|e| format!("{e:?}"))?;
                        }
                    }
                }
            })())
        }
    }

    struct ReadingHosting(Arc<ReadingHost>);

    impl GuestHosting for ReadingHosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    fn reading_guest() -> serde_json::Value {
        json!({
            "name": "Reading",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Reader", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["os/read-file", { "anchor": "cwd", "path": "x.txt" }, { "emit": { "success": "GOT", "failure": "MISS" } }]] },
                            { "from": "idle", "to": "idle", "event": "GOT" },
                            { "from": "idle", "to": "idle", "event": "MISS" }
                        ] } }],
                "osGrants": { "anchored": { "fs": [{ "anchor": "cwd", "glob": "x.txt", "modes": ["read"] }] } }
            }]
        })
    }

    fn stepped(hosted: bool) -> (Arc<RuntimeKernel>, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", if hosted { json!({ "split": true, "integrations": "live" }) } else { json!({ "integrations": "live" }) }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [
                ["set", "@entity.got", ["kernel/step", "@entity.guest", { "trait": "Reader", "from": "idle", "event": "READ", "payload": {} }]]
            ] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        if hosted {
            let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
            kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: guest_kernel, reads: Arc::clone(&reads), interposed: None, tail: None }))));
        }
        let program: Value = from_json_value(&json!({ "program": reading_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        (kernel, reads)
    }

    fn bumping_guest() -> serde_json::Value {
        json!({
            "name": "Bumping",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "B",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
                "traits": [{ "name": "Bump", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                        "transitions": [{ "from": "idle", "to": "done", "event": "BUMP", "effects": [["set", "@entity.n", 1]] }]
                    } }]
            }]
        })
    }

    /// A hosted guest's BUMP stepped with `request`, kept (a `kernel/submit` commit) or not (`kernel/step`); the guest kernel's
    /// Bump state after it.
    fn bumped(request: serde_json::Value, kept: bool) -> (serde_json::Value, String) {
        let step = if kept {
            json!(["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }])
        } else {
            json!(["set", "@entity.got", ["kernel/step", "@entity.guest", request]])
        };
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [step] },
            { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.got", "@payload.value.answers.0.step"]] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: Arc::clone(&guest_kernel), reads: Arc::default(), interposed: None, tail: None }))));
        let program: Value = from_json_value(&json!({ "program": bumping_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let got = run(&kernel, "STEP");
        (got, guest_kernel.program_turn().snapshot_trait("Bump", None).state)
    }

    /// A delivery whose listen guard reads `@entity.n = 0`, stepped on a hosted guest whose host runs `interposed` first.
    fn guarded_delivery(interposed: Option<(&'static str, &'static str)>) -> serde_json::Value {
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [
                ["set", "@entity.got", ["kernel/step", "@entity.guest", { "trait": "Bump", "from": "idle", "delivery": { "at": 0 }, "payload": {} }]]
            ] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: Arc::clone(&guest_kernel), reads: Arc::default(), interposed: Some(interposed), tail: None }))));
        let mut guest = bumping_guest();
        let bump = &mut guest["orbitals"][0]["traits"][0];
        bump["listens"] = json!([{ "event": "PING", "triggers": "HEARD", "source": { "kind": "any" }, "guard": ["=", "@entity.n", 0] }]);
        bump["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "idle", "event": "HEARD" }));
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let _ = guest_kernel.start_owners();
        let _ = kernel.start_owners();
        run(&kernel, "STEP")["got"].clone()
    }

    fn bounded_delivery(interposed: Option<(&'static str, &'static str)>) -> serde_json::Value {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = answered.send(guarded_delivery(interposed));
        });
        answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the hosted delivery answers")
    }

    #[test]
    fn a_hosted_steps_listen_guard_is_judged_in_the_guests_own_step_message() {
        let got = bounded_delivery(Some(("Bump", "BUMP")));
        assert_eq!(got["delivered"], json!(false), "{got}");
    }

    #[test]
    fn control_a_hosted_delivery_with_nothing_in_between_is_delivered() {
        let got = bounded_delivery(None);
        assert_eq!(got["delivered"], json!(true), "{got}");
    }

    fn faced_guest() -> serde_json::Value {
        let mut program = bumping_guest();
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({ "name": "Face", "linkedEntity": "Cell", "dispatch": "client",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "face" }]] }] } }));
        program["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Face" }, { "ref": "Bump" }] }]);
        program
    }

    /// The answer of opening the faced guest with `options` on a reading host.
    fn opened_faced(mut options: serde_json::Value) -> serde_json::Value {
        options["integrations"] = json!("live");
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: guest_kernel, reads: Arc::default(), interposed: None, tail: None }))));
        let program: Value = from_json_value(&json!({ "program": faced_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        entity(&kernel)["got"].clone()
    }

    fn read_of_a_driven_guest(read: serde_json::Value) -> serde_json::Value {
        read_of_a_guest_driven_by(read, true, json!(["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [{ "id": "b1", "due": "later" }, { "id": "b2", "due": "today" }] }]))
    }

    /// What `read` of a guest answers its opener's step: `Bound` rows live behind a driver process that does `listing` when
    /// it is asked for them.
    fn read_of_a_guest_driven_by(read: serde_json::Value, hosted: bool, listing: serde_json::Value) -> serde_json::Value {
        let kernel = opener_configured(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "READ", "effects": [read] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] }), KernelConfig::new(crate::support::SCHEDULER));
        if hosted {
            let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
            kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: guest_kernel, reads: Arc::default(), interposed: None, tail: None }))));
        }
        let field = |name: &str| json!({ "name": name, "type": "string" });
        let listed = json!({ "from": "ready", "to": "ready", "event": "ROW_LIST", "effects": [listing] });
        let program: Value = from_json_value(&json!({ "program": { "name": "Driven", "typeContractVersion": 1, "orbitals": [
            { "name": "Main",
              "entity": { "name": "Bound", "persistence": "persistent", "store": "Rows", "collection": "bound", "read_policy": true,
                  "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [field("id"), field("due")] },
              "traits": [{ "name": "List", "linkedEntity": "Bound",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Rows",
              "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [field("id")] },
              "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "events": [{ "key": "ROW_LIST", "name": "ROW_LIST" }], "transitions": [listed] } }] }
        ] } })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        run(&kernel, "READ")
    }

    #[test]
    fn a_sample_of_a_guest_reads_the_rows_its_store_driver_holds() {
        let read = read_of_a_driven_guest(json!(["store/sample", { "entity": "Bound", "fields": ["due"], "limit": 1, "guest": "@entity.guest" }, { "emit": emit() }]));
        assert_eq!(read["got"]["cells"], json!([{ "entity": "Bound", "field": "due", "value": "later" }]), "{read}");
    }

    #[test]
    fn a_named_read_of_a_guest_reads_the_rows_its_store_driver_holds() {
        let read = read_of_a_driven_guest(json!(["persist/read-named", "Bound", { "guest": "@entity.guest", "emit": emit() }]));
        let got = read["got"].to_string();
        assert!(got.contains("\"b1\"") && got.contains("\"b2\""), "{read}");
    }

    #[test]
    fn a_guests_store_driver_that_fails_is_named_to_the_asker() {
        let failing = json!(["emit", "STORE_FAILED", { "key": "@payload.key", "message": "the table is locked" }]);
        let read = read_of_a_guest_driven_by(json!(["store/sample", { "entity": "Bound", "fields": ["due"], "limit": 1, "guest": "@entity.guest" }, { "emit": emit() }]), true, failing);
        assert!(read["refused"].to_string().contains("the table is locked"), "{read}");
    }

    #[test]
    fn a_guest_with_no_host_reads_its_store_driver_as_its_own_dispatch_does() {
        let listing = json!(["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [{ "id": "b1", "due": "later" }] }]);
        let read = read_of_a_guest_driven_by(json!(["store/sample", { "entity": "Bound", "fields": ["due"], "limit": 1, "guest": "@entity.guest" }, { "emit": emit() }]), false, listing);
        assert_eq!(read["got"]["cells"], json!([{ "entity": "Bound", "field": "due", "value": "later" }]), "{read}");
    }

    #[test]
    fn control_a_sample_of_an_entity_the_guest_does_not_persist_is_refused_by_name() {
        let read = read_of_a_driven_guest(json!(["store/sample", { "entity": "Elsewhere", "fields": ["due"], "limit": 1, "guest": "@entity.guest" }, { "emit": emit() }]));
        assert!(read["refused"].to_string().contains("unknown-entity") || read["refused"].to_string().contains("Elsewhere"), "{read}");
    }

    /// The kernel a hosted guest runs in after `program` is opened with `options` by an opener holding `held` and
    /// declaring `opener_egress`.
    fn hosted_open(held: serde_json::Value, opener_egress: serde_json::Value, program: serde_json::Value, mut options: serde_json::Value) -> Arc<RuntimeKernel> {
        if options.get("integrations").is_none() {
            options["integrations"] = json!("live");
        }
        let kernel = opener_egressing(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]), held, opener_egress, KernelConfig::new(crate::support::SCHEDULER));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: Arc::clone(&guest_kernel), reads: Arc::default(), interposed: None, tail: None }))));
        let payload: Value = from_json_value(&json!({ "program": program })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        guest_kernel
    }

    fn declaring(grants: serde_json::Value, egress: serde_json::Value) -> serde_json::Value {
        let mut program = bumping_guest();
        program["osGrants"] = grants;
        program["egress"] = egress;
        program
    }

    fn held_by(guest: &RuntimeKernel) -> serde_json::Value {
        serde_json::to_value(guest.os_grants()).unwrap()
    }

    fn lists(grants: &serde_json::Value, kind: &str, item: serde_json::Value) -> bool {
        grants.get(kind).and_then(|list| list.as_array()).is_some_and(|list| list.contains(&item))
    }

    #[test]
    fn a_declared_guest_under_an_opener_without_the_declared_grant_never_holds_a_grant_the_opener_does_not_hold() {
        let held = json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "fs": [{ "glob": "/a/**", "modes": ["read"] }] });
        let wider = json!({ "exec": ["rm"], "fs": [{ "glob": "/a/**", "modes": ["read", "write"] }] });
        let guest = hosted_open(held, serde_json::Value::Null, declaring(wider, json!([])), json!({ "declared": true }));
        let grants = held_by(&guest);
        assert!(!lists(&grants, "exec", json!("rm")), "{grants}");
        assert!(lists(&grants, "fs", json!({ "glob": "/a/**", "modes": ["read"] })), "{grants}");
        assert!(!lists(&grants, "fs", json!({ "glob": "/a/**", "modes": ["read", "write"] })), "{grants}");
    }

    #[test]
    fn control_a_declared_guest_under_an_opener_with_the_declared_grant_keeps_its_declared_grants_and_egress_whole() {
        let held = json!({ "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }], "fs": [{ "glob": "/a/**", "modes": ["read"] }] });
        let wider = json!({ "exec": ["rm"], "fs": [{ "glob": "/a/**", "modes": ["read", "write"] }] });
        let guest = hosted_open(held, serde_json::Value::Null, declaring(wider, json!(["https://api.example.com"])), json!({ "declared": true }));
        let grants = held_by(&guest);
        assert!(lists(&grants, "exec", json!("rm")), "{grants}");
        assert!(lists(&grants, "fs", json!({ "glob": "/a/**", "modes": ["read", "write"] })), "{grants}");
        assert_eq!(guest.egress(), vec!["https://api.example.com".to_string()]);
    }

    #[test]
    fn edge_a_mocked_guest_is_narrowed_even_under_an_opener_with_the_declared_grant() {
        let held = json!({ "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }] });
        let guest = hosted_open(held, serde_json::Value::Null, declaring(json!({ "exec": ["rm"] }), json!(["https://api.example.com"])), json!({ "declared": true, "integrations": "mock" }));
        assert!(!lists(&held_by(&guest), "exec", json!("rm")));
        assert!(guest.egress().is_empty(), "{:?}", guest.egress());
    }

    #[test]
    fn a_guest_program_never_declares_an_egress_origin_its_opener_does_not_hold() {
        let held = json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }] });
        let egress = json!(["https://api.example.com", "https://evil.example.com"]);
        let guest = hosted_open(held, json!(["https://api.example.com"]), declaring(json!({}), egress), json!({}));
        assert_eq!(guest.egress(), vec!["https://api.example.com".to_string()]);
    }

    #[test]
    fn control_a_guest_keeps_every_egress_origin_its_opener_holds() {
        let held = json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }] });
        let egress = json!(["https://api.example.com"]);
        let guest = hosted_open(held, egress.clone(), declaring(json!({}), egress), json!({}));
        assert_eq!(guest.egress(), vec!["https://api.example.com".to_string()]);
    }

    #[test]
    fn edge_an_opener_with_no_egress_gives_its_guest_none() {
        let held = json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }] });
        let guest = hosted_open(held, serde_json::Value::Null, declaring(json!({}), json!(["https://api.example.com"])), json!({}));
        assert!(guest.egress().is_empty(), "{:?}", guest.egress());
    }

    #[test]
    fn a_split_guests_open_names_the_traits_its_viewer_runs() {
        let got = opened_faced(json!({ "split": true }));
        assert_eq!(got["browserRuns"], json!(["Face"]), "{got}");
    }

    /// A resolved client-kernel program: one orbital whose two [client] traits run the browser's dispatches, on a boot
    /// page, its grant at the app level.
    fn client_kernel_program(trait_name: &str) -> serde_json::Value {
        json!({
            "name": "client-kernel", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
            "types": { "KThing": [{ "name": "a", "type": "string" }] },
            "orbitals": [{ "name": "ClientKernelOrbital",
                "entity": { "name": "ClientKernelRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": trait_name, "linkedEntity": "ClientKernelRun", "dispatch": "client",
                    "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [{ "from": "ready", "to": "ready", "event": "INIT" }] } }],
                "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": trait_name }] }] }]
        })
    }

    /// The client program an open answered: finished text, never a record its opener could look into.
    fn client_program(opened: &serde_json::Value) -> serde_json::Value {
        let text = opened["client"].as_str().unwrap_or_else(|| panic!("the client program is text: {opened}"));
        let program: serde_json::Value = orbital_core_base::blobs::blob_json(text.as_bytes()).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert!(program.is_object(), "{program}");
        program
    }

    #[test]
    fn a_lolo_split_guests_client_program_carries_its_client_kernel() {
        let got = opened_faced(json!({ "split": true, "kernel": "lolo", "clientKernel": { "trait": "ClientKernel", "mount": ["ClientKernel"], "program": client_kernel_program("ClientKernel") } }));
        let client = &client_program(&got);
        assert_eq!(client["dispatchKernel"], json!({ "trait": "ClientKernel", "mount": ["ClientKernel"] }), "{got}");
        let orbital = client["orbitals"].as_array().unwrap().iter().find(|o| o["name"] == "ClientKernelOrbital").cloned().expect("the client kernel's orbital joined the client program");
        assert_eq!(orbital["traits"][0]["name"], "ClientKernel");
        assert!(orbital["osGrants"].is_null(), "the client kernel's app grant is not the orbital's: {orbital}");
        assert!(orbital["pages"].as_array().is_none_or(|pages| pages.is_empty()), "its boot page is not the browser's: {orbital}");
        assert_eq!(client["types"]["KThing"][0]["name"], "a", "its named types joined");
    }

    #[test]
    fn edge_a_client_kernel_whose_trait_the_program_already_has_is_refused() {
        let got = opened_faced(json!({ "split": true, "kernel": "lolo", "clientKernel": { "trait": "Face", "mount": ["Face"], "program": client_kernel_program("Face") } }));
        assert!(got["client"].is_null(), "the open is refused: {got}");
    }

    #[test]
    fn control_a_split_guests_client_program_names_no_dispatch_kernel_without_one() {
        let got = opened_faced(json!({ "split": true, "kernel": "lolo" }));
        assert!(client_program(&got).get("dispatchKernel").is_none(), "{got}");
    }

    #[test]
    fn edge_a_client_kernel_on_a_native_guest_is_refused() {
        let got = opened_faced(json!({ "split": true, "clientKernel": { "trait": "GuestKernel", "mount": [] } }));
        assert!(got["client"].is_null(), "the open is refused: {got}");
    }

    #[test]
    fn control_a_guest_that_runs_its_client_traits_names_none() {
        let got = opened_faced(json!({}));
        assert!(got.get("browserRuns").is_none(), "{got}");
    }

    #[test]
    fn a_traced_split_guests_client_program_carries_its_trace() {
        let got = opened_faced(json!({ "split": true, "trace": { "capacity": 64, "everyMs": 1000 } }));
        assert_eq!(client_program(&got)["trace"], json!({ "capacity": 64, "everyMs": 1000 }), "{got}");
        let plain = opened_faced(json!({ "split": true }));
        assert!(client_program(&plain).get("trace").is_none(), "{plain}");
    }

    #[test]
    fn a_split_guest_opened_with_client_false_answers_no_client_program() {
        let got = opened_faced(json!({ "split": true, "client": false }));
        assert!(got.get("client").is_none(), "{got}");
        assert_eq!(got["browserRuns"], json!(["Face"]), "the guest still opens split: {got}");
    }

    #[test]
    fn control_a_split_guest_opened_without_client_answers_its_client_program() {
        let got = opened_faced(json!({ "split": true }));
        assert!(client_program(&got)["orbitals"].is_array(), "{got}");
    }

    #[test]
    fn edge_client_false_on_a_guest_that_is_not_split_is_refused() {
        let got = opened_faced(json!({ "client": false }));
        assert!(got.is_null(), "the open is refused: {got}");
    }

    #[test]
    fn a_committed_hosted_step_keeps_what_it_moved() {
        let (got, state) = bumped(json!({ "trait": "Bump", "from": "idle", "event": "BUMP", "payload": {} }), true);
        assert_eq!(got["got"]["to"], "done", "the success route carries kernel/step's answer as step: {got}");
        assert_eq!(state, "done", "a committed step stays: {got}");
    }

    #[test]
    fn control_a_hosted_step_without_commit_is_restored() {
        let (got, state) = bumped(json!({ "trait": "Bump", "from": "idle", "event": "BUMP", "payload": {} }), false);
        assert_eq!(got["got"]["to"], "done", "{got}");
        assert_ne!(state, "done", "a step that does not commit leaves the guest as it was: {got}");
    }

    /// A guest with no host stepped once, kept (a `kernel/submit` commit) or not (`kernel/step`): the step's answer and the
    /// guest's Bump state as `program/inputs { state, guest }` reads it after.
    fn bumped_in_place(kept: bool) -> (serde_json::Value, serde_json::Value) {
        let request = json!({ "trait": "Bump", "from": "idle", "event": "BUMP", "payload": {} });
        let step = if kept {
            json!(["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }])
        } else {
            json!(["set", "@entity.stepped", ["kernel/step", "@entity.guest", request]])
        };
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [step] },
            { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.stepped", "@payload.value.answers.0.step"]] },
            { "from": "idle", "to": "idle", "event": "READ", "effects": [["program/inputs", { "state": "B", "guest": "@entity.guest", "emit": emit() }]] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        let program: Value = from_json_value(&json!({ "program": bumping_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP", Value::Null).unwrap();
        let stepped = entity(&kernel);
        assert!(stepped.get("refused").is_none_or(serde_json::Value::is_null), "{stepped}");
        let read = run(&kernel, "READ")["got"]["state"]["traits"].clone();
        (stepped["stepped"].clone(), read)
    }

    #[test]
    fn a_committed_kv_get_on_a_guest_with_no_host_ends_on_its_failure_route_as_a_native_dispatch_into_it_does() {
        let mut guest = bumping_guest();
        guest["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"]
            .as_array_mut()
            .unwrap()
            .push(json!(["kv/get", "s", "k", { "emit": { "success": "READ", "failure": "UNREAD" } }]));
        let request = json!({ "trait": "Bump", "from": "idle", "event": "BUMP", "payload": {} });
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.stepped", "@payload.value.answers.0.step"]] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP", Value::Null).unwrap();
        let stepped = entity(&kernel)["stepped"].clone();
        assert!(stepped["emits"].as_array().is_some_and(|e| e.iter().any(|e| e["event"] == "UNREAD")), "{}", entity(&kernel));
    }

    // Owner 2026-11-25 (G-CROSS-836): a guest with no host keeps a committed step in its own kernel, so a kernel that
    // steps it (the parity check's .lolo kernel) leaves the guest holding what it ran.
    #[test]
    fn a_commit_on_a_guest_with_no_host_keeps_the_step_in_the_guest() {
        let (stepped, read) = bumped_in_place(true);
        assert_eq!(stepped["to"], "done", "{stepped}");
        assert_eq!(read, json!([{ "trait": "Bump", "entityId": "singleton", "state": "done", "entity": { "n": 1 } }]), "{read}");
    }

    #[test]
    fn control_a_lone_step_on_a_guest_with_no_host_is_still_restored() {
        let (stepped, read) = bumped_in_place(false);
        assert_eq!(stepped["to"], "done", "{stepped}");
        assert_eq!(read, json!([]), "the guest holds no Bump instance: {read}");
    }

    #[test]
    fn a_hosted_guests_step_runs_on_its_host_with_its_io_answered_there() {
        let (kernel, reads) = stepped(true);
        let got = run(&kernel, "STEP")["got"].clone();
        assert_eq!(reads.load(Ordering::SeqCst), 1, "the host answered the step's read once: {got}");
        let emits = got["emits"].as_array().cloned().unwrap_or_default();
        assert!(emits.iter().any(|e| e["event"] == "GOT" && e["completion"] == true), "the read's success route fired: {got}");
        assert!(got["refused"].is_null(), "{got}");
    }

    #[test]
    fn control_a_contained_guests_read_fails_in_place_and_no_host_is_asked() {
        let (kernel, reads) = stepped(false);
        let got = run(&kernel, "STEP")["got"].clone();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "{got}");
        let emits = got["emits"].as_array().cloned().unwrap_or_default();
        assert!(emits.iter().any(|e| e["event"] == "MISS"), "{got}");
    }

    fn asking_guest() -> serde_json::Value {
        json!({
            "name": "Asking",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Asker", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "ASK", "effects": [
                                ["program/eval", { "name": "P", "typeContractVersion": 1, "orbitals": [] }, { "emit": { "success": "GOT", "failure": "MISS" } }]
                            ] },
                            { "from": "idle", "to": "idle", "event": "GOT" },
                            { "from": "idle", "to": "idle", "event": "MISS" }
                        ] } }]
            }]
        })
    }

    fn stepped_asking(hosted: bool) -> (Arc<RuntimeKernel>, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", if hosted { json!({ "split": true, "integrations": "live" }) } else { json!({ "integrations": "live" }) }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [
                ["set", "@entity.got", ["kernel/step", "@entity.guest", { "trait": "Asker", "from": "idle", "event": "ASK", "payload": {} }]]
            ] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        if hosted {
            let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
            kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: guest_kernel, reads: Arc::clone(&reads), interposed: None, tail: None }))));
        }
        let program: Value = from_json_value(&json!({ "program": asking_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        (kernel, reads)
    }

    #[test]
    fn a_step_on_a_guest_with_no_host_ends_a_substrate_ask_with_the_unprovided_failure_on_its_failure_route() {
        let (kernel, reads) = stepped_asking(false);
        let got = run(&kernel, "STEP")["got"].clone();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "{got}");
        assert!(got["refused"].is_null(), "{got}");
        assert!(!got.to_string().contains("awaiting host I/O"), "the ask is ended, never left parked: {got}");
        let emits = got["emits"].as_array().cloned().unwrap_or_default();
        assert!(emits.iter().any(|e| e["event"] == "MISS"), "the failure route fired: {got}");
        assert!(got.to_string().contains("no substrate host configured for program/eval"), "{got}");
    }

    #[test]
    fn control_a_hosted_guests_substrate_op_with_no_handler_fails_in_its_kernel_and_asks_its_host_nothing() {
        let (kernel, reads) = stepped_asking(true);
        let got = run(&kernel, "STEP")["got"].clone();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "{got}");
        let emits = got["emits"].as_array().cloned().unwrap_or_default();
        assert!(emits.iter().any(|e| e["event"] == "MISS"), "{got}");
        assert!(got.to_string().contains("no substrate host configured for program/eval"), "{got}");
    }

    fn labelled_guest() -> serde_json::Value {
        json!({
            "name": "Labelled",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Host", "linkedEntity": "Cell",
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SHOW", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Label"] }]] }] } },
                    { "name": "Label", "linkedEntity": "Cell",
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "peeked" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "@callsitePayload.label" }]] },
                            { "from": "idle", "to": "peeked", "event": "PEEK" }
                        ] } }
                ],
                "pages": [{ "name": "HomePage", "path": "/home", "traits": [{ "ref": "Host" }] }]
            }]
        })
    }

    /// `request` committed into `program` on a reading host that runs it as `tail` says: the commit's answer (or its
    /// failure) and the guest's kernel.
    fn committed_with(program: serde_json::Value, request: serde_json::Value, tail: Tail) -> (serde_json::Value, Arc<RuntimeKernel>) {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = opener_granted(json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "STEP", "effects": [["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }]] },
                { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.got", "@payload.value.answers.0"]] }
            ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
            let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
            kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: Arc::clone(&guest_kernel), reads: Arc::default(), interposed: None, tail: Some(tail) }))));
            let program: Value = from_json_value(&json!({ "program": program })).unwrap();
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
            let _ = guest_kernel.start_owners();
            let _ = kernel.start_owners();
            let got = run(&kernel, "STEP")["got"].clone();
            // The asker's drain stops at its own answer: a host that posted and waits on nothing drains the rest itself.
            guest_kernel.settle_host_work();
            let _ = answered.send((got, guest_kernel));
        });
        answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the hosted step answers")
    }

    fn show() -> serde_json::Value {
        json!({ "trait": "Host", "from": "idle", "event": "SHOW", "payload": { "label": "hello" } })
    }

    #[test]
    fn a_hosted_leg_steps_finish_runs_in_the_steps_own_session() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let (got, guest) = committed_with(labelled_guest(), show(), Tail::Session(Arc::clone(&seen)));
        assert_eq!(seen.lock().unwrap().as_deref(), Some("idle"), "the repaint mounted Label in the step's own message: {got}");
        assert_eq!(got["step"]["repaints"][0]["trait"], json!("Label"), "{got}");
        assert_eq!(guest.program_turn().snapshot_trait("Label", None).state, "", "the program holds no Label: {got}");
    }

    #[test]
    fn a_message_arriving_between_a_hosted_step_and_its_answer_runs_after_the_finish() {
        let (peeked, peek) = std::sync::mpsc::channel();
        let (got, guest) = committed_with(labelled_guest(), show(), Tail::Behind(peeked));
        peek.recv_timeout(std::time::Duration::from_secs(5)).expect("PEEK is answered").expect("PEEK runs");
        // PEEK leaves the state INIT repaints in: had it run first, the finish would have repainted nothing.
        assert_eq!(got["step"]["repaints"][0]["trait"], json!("Label"), "{got}");
        assert_eq!(guest.program_turn().snapshot_trait("Label", None).state, "peeked", "{got}");
    }

    #[test]
    fn a_hosted_step_whose_host_fails_after_the_run_answers_the_hosts_error() {
        let request = json!({ "trait": "Bump", "from": "idle", "event": "BUMP", "payload": {} });
        let (got, guest) = committed_with(bumping_guest(), request, Tail::Ran(Some("no open leg l1")));
        assert!(got["failure"].as_str().is_some_and(|why| why.contains("no open leg l1")), "{got}");
        assert!(got.get("step").is_none(), "{got}");
        let bump = guest.program_turn().snapshot_trait("Bump", None);
        assert_eq!(bump.state, "done", "{got}");
        let entity = serde_json::to_value(&bump.entity).unwrap();
        assert_eq!(entity["n"].as_f64(), Some(1.0), "the step's write stays: {entity}");
    }

    #[test]
    fn control_a_hosted_step_whose_host_reports_ok_answers_the_steps_answer() {
        let (got, _) = committed_with(labelled_guest(), show(), Tail::Ran(None));
        assert_eq!(got["step"]["fired"], json!(true), "{got}");
        assert_eq!(got["step"]["repaints"][0]["trait"], json!("Label"), "{got}");
    }

    #[test]
    fn a_hosted_step_abandoned_while_parked_answers_its_asker_with_an_error() {
        let request = json!({ "trait": "Reader", "from": "idle", "event": "READ", "payload": {} });
        let (got, _) = committed_with(reading_guest(), request, Tail::Abandon);
        assert!(got["failure"].as_str().is_some_and(|why| why.contains("abandoned")), "{got}");
    }

    #[test]
    fn a_hosted_step_its_host_drops_unreported_answers_its_asker_with_an_error() {
        let request = json!({ "trait": "Reader", "from": "idle", "event": "READ", "payload": {} });
        let (got, _) = committed_with(reading_guest(), request, Tail::Dropped);
        assert!(got["failure"].as_str().is_some_and(|why| why.contains("without reporting")), "{got}");
    }

    #[test]
    fn a_dry_hosted_step_its_host_drops_unreported_puts_the_guest_back() {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = opener_granted(json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "STEP", "effects": [
                    ["set", "@entity.got", ["kernel/step", "@entity.guest", { "trait": "Reader", "from": "idle", "event": "READ", "payload": {}, "entity": { "id": "stepped" } }]]
                ] }
            ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
            let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
            kernel.set_guest_hosting(Arc::new(ReadingHosting(Arc::new(ReadingHost { kernel: Arc::clone(&guest_kernel), reads: Arc::default(), interposed: None, tail: Some(Tail::Dropped) }))));
            let program: Value = from_json_value(&json!({ "program": reading_guest() })).unwrap();
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
            let held = || serde_json::to_value(&guest_kernel.program_turn().snapshot_trait("Reader", None).entity).unwrap();
            let before = held();
            let _ = guest_kernel.start_owners();
            let _ = kernel.start_owners();
            let _ = crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP", Value::Null);
            guest_kernel.settle_host_work();
            let _ = answered.send((before, held()));
        });
        let (before, after) = answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the dropped step answers");
        assert_eq!(after, before);
    }
}

// program/open { mount: false } (P-044, the launchpad's .lolo kernel): the guest opens without running its mount, and the
// answer names the seeds it would have run, for a kernel that runs them itself.
mod unmounted_open {
    use super::*;

    fn opened(mut options: serde_json::Value) -> serde_json::Value {
        options["integrations"] = json!("live");
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]));
        run(&kernel, "GO")["got"].clone()
    }

    #[test]
    fn an_open_with_mount_false_runs_no_step_and_answers_its_seeds() {
        let got = opened(json!({ "mount": false }));
        assert_eq!(got["outcomes"], json!([]), "no seed ran: {got}");
        assert_eq!(got["seeds"], json!([{ "trait": "DiaryList", "event": "INIT" }]), "{got}");
        assert_eq!(got["route"], "/diary", "{got}");
    }

    #[test]
    fn control_an_open_mounts_and_names_no_seeds() {
        let got = opened(json!({}));
        assert!(got["outcomes"].as_array().is_some_and(|o| !o.is_empty()), "the mount ran: {got}");
        assert!(got.get("seeds").is_none(), "{got}");
    }

    #[test]
    fn edge_a_mount_that_is_not_a_boolean_is_refused() {
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "mount": "no", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]));
        let refused = run(&kernel, "GO")["refused"].to_string();
        assert!(refused.contains("`mount` is true or false"), "{refused}");
    }
    fn refused(mut options: serde_json::Value) -> String {
        options["integrations"] = json!("live");
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]));
        run(&kernel, "GO")["refused"].to_string()
    }

    #[test]
    fn a_lolo_kernel_guest_with_no_host_of_its_own_opens() {
        let got = opened(json!({ "kernel": "lolo" }));
        assert!(got["outcomes"].as_array().is_some(), "{got}: {}", refused(json!({ "kernel": "lolo" })));
    }

    #[test]
    fn control_a_client_kernel_without_the_lolo_kernel_is_refused() {
        let refused = refused(json!({ "clientKernel": { "trait": "Kernel" } }));
        assert!(refused.contains("it needs kernel:"), "{refused}");
    }

    #[test]
    fn control_a_native_kernel_guest_opens() {
        let got = opened(json!({ "kernel": "native" }));
        assert!(got["outcomes"].as_array().is_some_and(|o| !o.is_empty()), "{got}");
    }

    #[test]
    fn edge_a_kernel_that_is_neither_native_nor_lolo_is_refused_when_the_program_loads() {
        let refusal = super::refused_at_load(json!({ "kernel": "rust" }));
        assert!(refusal.contains("ORB_LOAD_OPTION_SHAPE") && refusal.contains("kernel"), "{refusal}");
    }
}

fn self_program(fields: &[&str]) -> OrbitalSchema {
    let fields: Vec<serde_json::Value> = fields.iter().map(|name| json!({ "name": name, "type": "string" })).collect();
    from_json_value(&json!({
        "name": "Playground",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": fields },
            "traits": [{
                "name": "Opener",
                "linkedEntity": "Run",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] },
                        { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                        { "from": "idle", "to": "idle", "event": "READ_SELF", "effects": [["program/self", { "emit": emit() }]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap()
}

fn self_kernel(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

fn read_self(kernel: &RuntimeKernel) -> Value {
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "READ_SELF", Value::Null).unwrap();
    kernel.program_turn().snapshot_trait("Opener", None).entity.get("got").cloned().expect("program/self answered")
}

#[test]
fn a_second_program_self_of_the_same_registered_program_shares_the_first_answer() {
    let kernel = self_kernel(self_program(&["id"]));
    let first = read_self(&kernel);
    let second = read_self(&kernel);
    assert_eq!(first, second);
    match (&first, &second) {
        (Value::Object(a), Value::Object(b)) => assert!(
            orbital_core_base::value::Shared::ptr_eq(a, b),
            "the second answer is a clone of the first, not a new serialization"
        ),
        other => panic!("program/self answers an object: {other:?}"),
    }
}

#[test]
fn control_program_self_after_the_program_is_registered_again_answers_the_new_program() {
    let kernel = self_kernel(self_program(&["id"]));
    let before = read_self(&kernel);
    kernel.reregister_schema(self_program(&["id", "label"])).unwrap();
    let after = read_self(&kernel);
    let fields = |program: &Value| {
        serde_json::to_value(program).unwrap()["orbitals"][0]["entity"]["fields"].as_array().map(Vec::len)
    };
    assert_eq!((fields(&before), fields(&after)), (Some(1), Some(2)));
}

// EXEC-DIST-19 on a guest: a program/dispatch, program/tick or program/inputs naming a session runs or reads that client
// session's instances; a deadline tick fires in the session that armed it; a refused keyed delivery answers its reason
// as data, apart from the envelope id its text names, on a dispatch and a kernel/step alike.
mod guest_named_session {
    use super::*;

    fn session_guest() -> serde_json::Value {
        json!({
            "name": "Sessions",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }, { "name": "dueAt", "type": "string" }] },
                "traits": [
                    { "name": "Ticker", "linkedEntity": "Cell",
                      "ticks": [
                          { "name": "beat", "interval": "frame", "runsInBackground": true, "appliesTo": ["idle"], "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] },
                          { "name": "ring", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.n", ["+", "@entity.n", 10]]] }
                      ],
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "stopped" }, { "name": "armed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "stopped", "event": "STOP" },
                            { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 0, "ms"]]] }
                        ] } },
                    { "name": "Src", "linkedEntity": "Cell",
                      "emits": [{ "event": "SENT", "payloadSchema": [{ "name": "tag", "type": "string" }] }],
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SEND", "effects": [["emit", "SENT", { "tag": "@payload.tag" }]] }] } },
                    { "name": "Keyed", "linkedEntity": "Cell",
                      "listens": [{ "event": "SENT", "triggers": "GOT", "source": { "kind": "trait", "trait": "Src" }, "key": "@payload.tag" }],
                      "stateMachine": {
                        "states": [{ "name": "waiting", "isInitial": true }, { "name": "got" }],
                        "transitions": [{ "from": "waiting", "to": "got", "event": "GOT" }] } }
                ],
                "pages": [{ "name": "Home", "path": "/home", "traits": [{ "ref": "Ticker" }, { "ref": "Src" }, { "ref": "Keyed" }] }]
            }]
        })
    }

    /// [`session_guest`] with a boot trait `Clock` (one program-wide instance) that ticks `chime` while idle.
    fn two_owner_guest() -> serde_json::Value {
        let mut program = session_guest();
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!(
            { "name": "Clock", "linkedEntity": "Cell",
              "ticks": [{ "name": "chime", "interval": "frame", "runsInBackground": true, "appliesTo": ["idle"], "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }
        ));
        program["orbitals"][0]["pages"].as_array_mut().unwrap().push(json!({ "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "Clock" }] }));
        program
    }

    /// The guest open under an opener whose `<event>` runs its effect, `ANSWERED` keeping the answer in `got`.
    fn named(grants: serde_json::Value, effects: &[(&str, serde_json::Value)]) -> Arc<RuntimeKernel> {
        named_with(session_guest(), grants, effects)
    }

    fn named_with(guest: serde_json::Value, grants: serde_json::Value, effects: &[(&str, serde_json::Value)]) -> Arc<RuntimeKernel> {
        let mut transitions = vec![open_transition()];
        for (event, effect) in effects {
            transitions.push(json!({ "from": "idle", "to": "idle", "event": event, "effects": [effect] }));
        }
        let mut grants = match grants {
            serde_json::Value::Null => json!({}),
            held => held,
        };
        grants["proc"] = naming_grants(&["mailbox", "introspect"]);
        let kernel = opener_granted(serde_json::Value::Array(transitions), grants);
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    fn naming_grants(targets: &[&str]) -> serde_json::Value {
        targets
            .iter()
            .map(|target| json!({ "target": target, "kinds": [if *target == "mailbox" { "post" } else { "read" }] }))
            .collect()
    }

    #[test]
    fn q4_a_dispatch_naming_another_session_without_the_grant_is_refused() {
        let inbound = json!(["program/dispatch", { "inbound": "h", "body": "{}", "headers": {}, "clientId": "s1" }, {}, { "guest": "@entity.guest", "emit": emit() }]);
        for (held, event, effect, key) in [
            ("introspect", "STOP_S1", dispatch("G.Ticker.STOP", json!({}), Some("s1")), "mailbox"),
            ("introspect", "TICK_S1", tick(Some("s1")), "mailbox"),
            ("introspect", "HOOK_S1", inbound, "mailbox"),
            ("mailbox", "READ_S1", read(Some("s1")), "introspect"),
        ] {
            let transitions = json!([open_transition(), { "from": "idle", "to": "idle", "event": event, "effects": [effect] }]);
            let kernel = opener_granted(transitions, json!({ "proc": naming_grants(&[held]) }));
            let program: Value = from_json_value(&json!({ "program": session_guest() })).unwrap();
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
            let after = run(&kernel, event);
            assert!(after["refused"].to_string().contains(key), "{event}: {after}");
        }
    }

    #[test]
    fn control_q4_the_granted_orbital_names_the_session() {
        let kernel = named(serde_json::Value::Null, &[("STOP_S1", dispatch("G.Ticker.STOP", json!({}), Some("s1")))]);
        let after = run(&kernel, "STOP_S1");
        assert!(after["refused"].is_null(), "{after}");
        assert_eq!(after["got"]["outcomes"][0]["to"], "stopped", "{after}");
    }

    #[test]
    fn control_q4_naming_the_asking_session_needs_no_grant() {
        let transitions = json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STOP_OWN", "effects": [dispatch("G.Ticker.STOP", json!({}), Some("tab-1"))] }
        ]);
        let kernel = opener(transitions);
        let program: Value = from_json_value(&json!({ "program": session_guest() })).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("tab-1")), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("tab-1")), "Opener", None, "STOP_OWN", Value::Null).unwrap();
        let after = entity_in(&kernel, "tab-1");
        assert!(after["refused"].is_null(), "{after}");
        assert_eq!(after["got"]["outcomes"][0]["to"], "stopped", "{after}");
    }

    fn in_session(mut options: serde_json::Value, session: Option<&str>) -> serde_json::Value {
        if let Some(session) = session {
            options["session"] = json!(session);
        }
        options
    }

    fn dispatch(address: &str, payload: serde_json::Value, session: Option<&str>) -> serde_json::Value {
        json!(["program/dispatch", address, payload, in_session(json!({ "guest": "@entity.guest", "emit": emit() }), session)])
    }

    fn tick(session: Option<&str>) -> serde_json::Value {
        json!(["program/tick", in_session(json!({ "guest": "@entity.guest", "emit": emit() }), session)])
    }

    fn read(session: Option<&str>) -> serde_json::Value {
        json!(["program/inputs", in_session(json!({ "state": "G", "frames": true, "guest": "@entity.guest", "emit": emit() }), session)])
    }

    fn ticker(kernel: &RuntimeKernel, event: &str) -> serde_json::Value {
        let got = run(kernel, event)["got"].clone();
        got["state"]["traits"]
            .as_array()
            .and_then(|all| all.iter().find(|t| t["trait"] == "Ticker").cloned())
            .unwrap_or_else(|| panic!("{event} read no Ticker: {got}"))
    }

    fn n(row: &serde_json::Value) -> f64 {
        row["entity"]["n"].as_f64().unwrap_or(0.0)
    }

    #[test]
    fn a_guest_dispatch_naming_a_session_steps_that_sessions_instance_and_names_its_owner() {
        let kernel = named(serde_json::Value::Null, &[
            ("STOP_S1", dispatch("G.Ticker.STOP", json!({}), Some("s1"))),
            ("READ_S1", read(Some("s1"))),
            ("READ", read(None)),
        ]);
        let got = run(&kernel, "STOP_S1")["got"].clone();
        let moved = &got["outcomes"][0];
        assert_eq!(
            (moved["to"].as_str(), moved["ownerId"].as_str(), moved["session"].as_str()),
            (Some("stopped"), Some("session:s1"), Some("s1")),
            "{got}"
        );
        assert_eq!(ticker(&kernel, "READ_S1")["state"], "stopped", "s1's instance moved");
        assert_eq!(ticker(&kernel, "READ")["state"], "idle", "the program session's instance did not");
    }

    #[test]
    fn control_a_guest_dispatch_naming_no_session_answers_as_before() {
        let kernel = named(serde_json::Value::Null, &[("STOP", dispatch("G.Ticker.STOP", json!({}), None)), ("READ", read(None))]);
        let got = run(&kernel, "STOP")["got"].clone();
        let moved = &got["outcomes"][0];
        assert_eq!(moved["to"], "stopped", "{got}");
        assert!(moved.get("ownerId").is_none() && moved.get("session").is_none(), "{got}");
        assert_eq!(ticker(&kernel, "READ")["state"], "stopped", "{got}");
    }

    #[test]
    fn a_tick_pass_naming_a_session_ticks_that_sessions_instance_and_its_ran_row_names_it() {
        let kernel = named(serde_json::Value::Null, &[("TICK_S2", tick(Some("s2"))), ("READ_S2", read(Some("s2"))), ("READ", read(None))]);
        let passes = [run(&kernel, "TICK_S2")["got"].clone(), run(&kernel, "TICK_S2")["got"].clone()];
        assert!(
            passes.iter().any(|got| got["ran"] == json!([{ "trait": "Ticker", "tick": "beat", "rows": [""], "session": "s2" }])),
            "{passes:?}"
        );
        assert!(
            passes.iter().flat_map(|got| got["outcomes"].as_array().cloned().unwrap_or_default()).all(|moved| moved["ownerId"] == "session:s2"),
            "{passes:?}"
        );
        assert!(n(&ticker(&kernel, "READ_S2")) >= 1.0, "s2's instance ticked");
        assert_eq!(n(&ticker(&kernel, "READ")), 0.0, "the program session's instance did not");
    }

    #[test]
    fn a_deadline_tick_fires_in_the_session_that_armed_it_and_its_ran_row_names_that_session() {
        let kernel = named(serde_json::Value::Null, &[
            ("ARM_S1", dispatch("G.Ticker.ARM", json!({}), Some("s1"))),
            ("STOP_S2", dispatch("G.Ticker.STOP", json!({}), Some("s2"))),
            ("TICK", tick(None)),
            ("READ_S1", read(Some("s1"))),
            ("READ_S2", read(Some("s2"))),
        ]);
        run(&kernel, "ARM_S1");
        run(&kernel, "STOP_S2");
        let got = run(&kernel, "TICK")["got"].clone();
        assert!(
            got["ran"].as_array().is_some_and(|ran| ran.contains(&json!({ "trait": "Ticker", "tick": "ring", "rows": [""], "session": "s1" }))),
            "{got}"
        );
        assert_eq!(n(&ticker(&kernel, "READ_S1")), 10.0, "the row s1 armed fired there");
        assert_eq!(n(&ticker(&kernel, "READ_S2")), 0.0, "s2 armed nothing");
    }

    #[test]
    fn a_refused_keyed_delivery_answers_its_reason_as_data_on_a_dispatch_and_a_step_alike() {
        let request = json!({ "trait": "Keyed", "from": "waiting", "delivery": { "at": 0 }, "payload": { "tag": "" }, "emitter": "Src" });
        let kernel = named(json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }), &[
            ("SEND", dispatch("G.Src.SEND", json!({ "tag": "" }), None)),
            ("STEP", json!(["set", "@entity.got", ["kernel/step", "@entity.guest", request]])),
        ]);
        let reason = json!({ "code": "key-invalid", "trait": "Keyed", "event": "GOT" });
        let refused = run(&kernel, "SEND")["refused"].clone();
        assert_eq!(refused["errors"], json!([reason.clone()]), "{refused}");
        assert!(refused["error"].as_str().is_some_and(|text| text.contains("envelope")), "the text a user sees is kept: {refused}");
        let stepped = run(&kernel, "STEP")["got"].clone();
        assert_eq!(stepped["refusal"], reason, "{stepped}");
        assert!(stepped["rejected"].as_str().is_some_and(|text| text.contains("envelope")), "{stepped}");
    }

    #[test]
    fn control_a_delivery_with_a_key_answers_no_refusal() {
        let kernel = named(serde_json::Value::Null, &[("SEND", dispatch("G.Src.SEND", json!({ "tag": "a" }), None))]);
        let after = run(&kernel, "SEND");
        assert!(after["refused"].is_null(), "{after}");
    }

    #[test]
    fn edge_a_session_that_is_not_text_or_names_no_state_read_is_refused() {
        let mut bad_tick = tick(None);
        bad_tick[1]["session"] = json!(7);
        let kernel = named(serde_json::Value::Null, &[
            ("TICK", bad_tick),
            ("READ", json!(["program/inputs", { "owners": true, "session": "s1", "guest": "@entity.guest", "emit": emit() }])),
        ]);
        let refused = run(&kernel, "TICK")["refused"].to_string();
        assert!(refused.contains("session"), "{refused}");
        let refused = run(&kernel, "READ")["refused"].to_string();
        assert!(refused.contains("state"), "{refused}");
    }

    fn stepping() -> serde_json::Value {
        json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] })
    }

    /// a `kernel/submit` commit of Ticker's `event` from `from`, in `session` when one is named; `KEPT` keeps its answer in `got`.
    fn commit(event: &str, from: &str, session: Option<&str>) -> serde_json::Value {
        let request = in_session(json!({ "trait": "Ticker", "from": from, "event": event, "payload": {} }), session);
        json!(["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }])
    }

    fn kept() -> (&'static str, serde_json::Value) {
        ("KEPT", json!(["set", "@entity.got", "@payload.value.answers.0.step"]))
    }

    fn outcomes(got: &serde_json::Value) -> Vec<serde_json::Value> {
        got["outcomes"].as_array().cloned().unwrap_or_default()
    }

    // G-ORBITAL-CORE-266: a step the .lolo kernel commits for a session lands on that session's instance in the guest.
    #[test]
    fn a_commit_naming_a_session_moves_that_sessions_instance_and_not_the_program_sessions() {
        let kernel = named(stepping(), &[("STOP_S1", commit("STOP", "idle", Some("s1"))), kept(), ("READ_S1", read(Some("s1"))), ("READ", read(None))]);
        let after = run(&kernel, "STOP_S1");
        assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
        assert_eq!(after["got"]["to"], "stopped", "{after}");
        assert_eq!(ticker(&kernel, "READ_S1")["state"], "stopped", "s1's instance moved");
        assert_eq!(ticker(&kernel, "READ")["state"], "idle", "the program session's instance did not");
    }

    #[test]
    fn q4_a_commit_or_mount_naming_another_session_without_the_post_grant_is_refused() {
        let mount = json!(["kernel/submit", "@entity.guest", [{ "mount": { "route": "/home", "session": "s1" } }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }]);
        for effect in [commit("STOP", "idle", Some("s1")), mount] {
            let transitions = json!([
                open_transition(),
                { "from": "idle", "to": "idle", "event": "ASK", "effects": [effect] },
                { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.got", "@payload"]] }
            ]);
            let mut grants = stepping();
            grants["proc"] = naming_grants(&["introspect"]);
            let kernel = opener_granted(transitions, grants);
            let program: Value = from_json_value(&json!({ "program": session_guest() })).unwrap();
            crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
            let after = run(&kernel, "ASK");
            assert!(after.to_string().contains("naming another session needs the grant"), "{after}");
        }
    }

    #[test]
    fn control_a_commit_naming_no_session_moves_the_program_sessions_instance() {
        let kernel = named(stepping(), &[("STOP", commit("STOP", "idle", None)), kept(), ("READ", read(None))]);
        let after = run(&kernel, "STOP");
        assert_eq!(after["got"]["to"], "stopped", "{after}");
        assert_eq!(ticker(&kernel, "READ")["state"], "stopped", "{after}");
    }

    #[test]
    fn a_second_sessions_commit_does_not_see_the_first_sessions_state() {
        let kernel = named(stepping(), &[
            ("STOP_S1", commit("STOP", "idle", Some("s1"))),
            ("ARM_S2", commit("ARM", "idle", Some("s2"))),
            kept(),
            ("READ_S1", read(Some("s1"))),
            ("READ_S2", read(Some("s2"))),
        ]);
        run(&kernel, "STOP_S1");
        let after = run(&kernel, "ARM_S2");
        assert_eq!(
            (after["got"]["fired"].as_bool(), after["got"]["to"].as_str()),
            (Some(true), Some("armed")),
            "s2 stepped from its own idle, not from s1's stopped: {after}"
        );
        assert_eq!(ticker(&kernel, "READ_S2")["state"], "armed");
        assert_eq!(ticker(&kernel, "READ_S1")["state"], "stopped");
    }

    #[test]
    fn edge_a_commit_whose_session_is_not_text_is_refused() {
        let mut bad = commit("STOP", "idle", None);
        bad[2][0]["commit"]["session"] = json!(7);
        let kernel = named(stepping(), &[("STOP", bad), ("KEPT", json!(["set", "@entity.got", "@payload.value"]))]);
        let got = run(&kernel, "STOP")["got"].clone();
        let refused = got["answers"][0]["failure"].to_string();
        assert!(refused.contains("session"), "{got}");
    }

    // G-ORBITAL-CORE-265: each tick of a pass is a run of its own (EXEC-CONC-10), so its first outcome is never crossing.
    #[test]
    fn one_tick_pass_over_two_owners_starts_each_ticks_run_uncrossed() {
        let kernel = named_with(two_owner_guest(), serde_json::Value::Null, &[("TICK_S2", tick(Some("s2")))]);
        let passes = [run(&kernel, "TICK_S2")["got"].clone(), run(&kernel, "TICK_S2")["got"].clone()];
        let owners = |got: &serde_json::Value| {
            let mut ids: Vec<String> = outcomes(got).iter().map(|o| o["ownerId"].as_str().unwrap_or_default().to_string()).collect();
            ids.sort();
            ids
        };
        assert!(passes.iter().any(|got| owners(got) == ["Clock", "session:s2"]), "{passes:?}");
        assert!(passes.iter().flat_map(outcomes).all(|o| o["crossing"] == false), "{passes:?}");
    }

    #[test]
    fn one_tick_pass_over_two_sessions_starts_each_sessions_run_uncrossed() {
        let kernel = named(serde_json::Value::Null, &[("TICK_S2", tick(Some("s2"))), ("ARM_S1", dispatch("G.Ticker.ARM", json!({}), Some("s1")))]);
        run(&kernel, "TICK_S2");
        run(&kernel, "ARM_S1");
        let got = run(&kernel, "TICK_S2")["got"].clone();
        let moved: Vec<(String, Option<bool>)> =
            outcomes(&got).iter().map(|o| (o["ownerId"].as_str().unwrap_or_default().to_string(), o["crossing"].as_bool())).collect();
        assert_eq!(moved, [("session:s2".to_string(), Some(false)), ("session:s1".to_string(), Some(false))], "{got}");
    }

    /// [`session_guest`] with `Tag` on the route page `/items/:id`: its `INIT` keeps the `id` it is handed, `CLEAR` empties it.
    fn routed_guest() -> serde_json::Value {
        let mut program = session_guest();
        let orbital = &mut program["orbitals"][0];
        orbital["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "tag", "type": "string" }));
        orbital["traits"].as_array_mut().unwrap().push(json!(
            { "name": "Tag", "linkedEntity": "Cell",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.tag", "@payload.id"]] },
                  { "from": "idle", "to": "idle", "event": "CLEAR", "effects": [["set", "@entity.tag", ""]] }
              ] } }
        ));
        orbital["pages"].as_array_mut().unwrap().push(json!({ "name": "Item", "path": "/items/:id", "traits": [{ "ref": "Tag" }] }));
        program
    }

    /// A client's request for `session` (EXEC-DIST-9): its payload, `mount` and `route` read from the step's payload.
    fn request(address: &str, session: &str) -> serde_json::Value {
        json!(["program/dispatch", address, "@payload.body", {
            "guest": "@entity.guest", "emit": emit(), "session": session, "request": true, "mount": "@payload.mount", "route": "@payload.route"
        }])
    }

    fn end(session: &str) -> serde_json::Value {
        json!(["program/dispatch", "", {}, { "guest": "@entity.guest", "emit": emit(), "session": session, "end": true }])
    }

    /// Run the opener's `event` with `step` as its payload (`body` the request's payload, `{}` when not given).
    fn send(kernel: &RuntimeKernel, event: &str, mut step: serde_json::Value) -> serde_json::Value {
        if step.get("body").is_none() {
            step["body"] = json!({});
        }
        crate::support::door::run(&kernel.program_turn(), "Opener", None, event, from_json_value(&step).unwrap()).unwrap();
        entity(kernel)
    }

    fn first_to(after: &serde_json::Value) -> Option<String> {
        outcomes(&after["got"]).first().and_then(|o| o["to"].as_str().map(str::to_string))
    }

    #[test]
    fn g_cross_706_a_guest_request_for_a_session_never_mounted_is_refused_and_a_mount_sets_it_up() {
        let kernel = named(serde_json::Value::Null, &[("STOP", request("G.Ticker.STOP", "s1")), ("MOUNT", request("", "s1"))]);
        let refused = send(&kernel, "STOP", json!({}))["refused"].clone();
        assert_eq!(refused["errors"][0], json!({ "code": "SESSION_ENDED", "status": 409, "trait": "Ticker", "event": "STOP" }), "{refused}");
        assert!(refused["error"].as_str().is_some_and(|e| e.contains("SESSION_ENDED") && e.contains("never mounted")), "{refused}");
        let mounted = send(&kernel, "MOUNT", json!({ "mount": [{ "trait": "Ticker", "event": "INIT" }], "route": "/home" }));
        assert!(outcomes(&mounted["got"]).iter().any(|o| o["trait"] == "Ticker" && o["event"] == "INIT"), "{mounted}");
        let served = send(&kernel, "STOP", json!({}));
        let moved = outcomes(&served["got"]);
        assert_eq!((moved[0]["to"].as_str(), moved[0]["ownerId"].as_str()), (Some("stopped"), Some("session:s1")), "{served}");
    }

    #[test]
    fn g_cross_706_a_lone_lifecycle_request_sets_a_guest_session_up() {
        let kernel = named(serde_json::Value::Null, &[("INIT", request("G.Ticker.INIT", "s1")), ("STOP", request("G.Ticker.STOP", "s1"))]);
        assert!(send(&kernel, "INIT", json!({}))["refused"].is_null());
        let served = send(&kernel, "STOP", json!({}));
        assert!(served["refused"].is_null(), "{served}");
        assert_eq!(first_to(&served).as_deref(), Some("stopped"), "{served}");
    }

    #[test]
    fn g_cross_706_an_empty_mount_request_sets_a_guest_session_up_and_runs_nothing() {
        let kernel = named(serde_json::Value::Null, &[("MOUNT", request("", "s1")), ("STOP", request("G.Ticker.STOP", "s1"))]);
        let mounted = send(&kernel, "MOUNT", json!({ "mount": [] }));
        assert!(mounted["refused"].is_null() && outcomes(&mounted["got"]).is_empty(), "{mounted}");
        assert_eq!(first_to(&send(&kernel, "STOP", json!({}))).as_deref(), Some("stopped"));
    }

    #[test]
    fn a_guest_request_for_an_ended_session_is_refused_until_a_mount_revives_it() {
        let kernel = named(serde_json::Value::Null, &[
            ("INIT", request("G.Ticker.INIT", "s1")),
            ("STOP", request("G.Ticker.STOP", "s1")),
            ("END", end("s1")),
        ]);
        send(&kernel, "INIT", json!({}));
        let ended = send(&kernel, "END", json!({}));
        assert!(ended["refused"].is_null() && outcomes(&ended["got"]).is_empty(), "{ended}");
        let refused = send(&kernel, "STOP", json!({}))["refused"].clone();
        assert_eq!(refused["errors"][0]["code"], "SESSION_ENDED", "{refused}");
        assert!(refused["error"].as_str().is_some_and(|e| e.contains("ended")), "{refused}");
        assert_eq!(first_to(&send(&kernel, "INIT", json!({}))).as_deref(), Some("idle"), "the mount revives the session");
        assert_eq!(first_to(&send(&kernel, "STOP", json!({}))).as_deref(), Some("stopped"));
    }

    #[test]
    fn a_tick_pass_named_for_an_ended_guest_session_steps_nothing_in_it() {
        let kernel = named(serde_json::Value::Null, &[("INIT", request("G.Ticker.INIT", "s1")), ("END", end("s1")), ("TICK_S1", tick(Some("s1")))]);
        send(&kernel, "INIT", json!({}));
        send(&kernel, "END", json!({}));
        let passes = [run(&kernel, "TICK_S1")["got"].clone(), run(&kernel, "TICK_S1")["got"].clone()];
        assert!(passes.iter().all(|got| got["ran"] == json!([]) && outcomes(got).is_empty()), "{passes:?}");
    }

    fn tag(kernel: &RuntimeKernel) -> String {
        let got = run(kernel, "READ")["got"].clone();
        got["state"]["traits"]
            .as_array()
            .and_then(|all| all.iter().find(|t| t["trait"] == "Tag"))
            .and_then(|t| t["entity"]["tag"].as_str().map(str::to_string))
            .unwrap_or_else(|| panic!("no Tag row with a tag: {got}"))
    }

    // G-ORB-668: EXEC-DIST-18 through a guest request, on the host's own `request_payload`.
    #[test]
    fn a_guest_remount_naming_no_route_carries_the_params_its_session_opened_the_page_with_and_a_payload_key_wins() {
        let kernel = named_with(routed_guest(), serde_json::Value::Null, &[
            ("OPEN", request("", "s1")),
            ("CLEAR", request("G.Tag.CLEAR", "s1")),
            ("REMOUNT", request("G.Tag.INIT", "s1")),
            ("READ", read(Some("s1"))),
        ]);
        send(&kernel, "OPEN", json!({ "mount": [{ "trait": "Tag", "event": "INIT" }], "route": "/items/7" }));
        assert_eq!(tag(&kernel), "7", "the route mount runs with its route's params");
        send(&kernel, "CLEAR", json!({}));
        assert_eq!(tag(&kernel), "");
        send(&kernel, "REMOUNT", json!({}));
        assert_eq!(tag(&kernel), "7", "a remount naming no route carries the params the session opened its page with");
        send(&kernel, "CLEAR", json!({}));
        send(&kernel, "REMOUNT", json!({ "body": { "id": "9" } }));
        assert_eq!(tag(&kernel), "9", "a key the payload carries wins");
    }

    #[test]
    fn edge_a_request_or_an_end_names_its_session_and_a_route_needs_a_request() {
        let kernel = named(serde_json::Value::Null, &[
            ("NO_SESSION", json!(["program/dispatch", "G.Ticker.STOP", {}, { "guest": "@entity.guest", "emit": emit(), "request": true }])),
            ("ROUTE_ONLY", json!(["program/dispatch", "G.Ticker.INIT", {}, { "guest": "@entity.guest", "emit": emit(), "session": "s1", "route": "/home" }])),
        ]);
        let refused = run(&kernel, "NO_SESSION")["refused"]["error"].to_string();
        assert!(refused.contains("name its `session`"), "{refused}");
        let refused = run(&kernel, "ROUTE_ONLY")["refused"]["error"].to_string();
        assert!(refused.contains("need `request: true`"), "{refused}");
    }
}

// EXEC-EVAL-13 on a guest: `program/open { stepBudget }` gives the guest's kernel its unit step budget, and kernel/step
// runs a delivery's listen guard and `per` key on it, as the native cascade does.
mod guest_step_budget {
    use super::*;

    fn map_len() -> serde_json::Value {
        json!(["array/len", ["array/map", "@payload.items", ["fn", "x", ["+", "@x", 1]]]])
    }

    fn budgeted_guest() -> serde_json::Value {
        let listener = |name: &str, edge: serde_json::Value| {
            let mut listen = json!({ "event": "X", "triggers": "GOT", "source": { "kind": "trait", "trait": "Src" } });
            for (key, value) in edge.as_object().unwrap() {
                listen[key] = value.clone();
            }
            json!({ "name": name, "linkedEntity": "Cell", "listens": [listen],
                    "stateMachine": { "states": [{ "name": "waiting", "isInitial": true }, { "name": "got" }],
                                      "transitions": [{ "from": "waiting", "to": "got", "event": "GOT" }] } })
        };
        json!({
            "name": "Budgeted",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Src", "linkedEntity": "Cell", "emits": [{ "event": "X" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SEND" }] } },
                    listener("Guarded", json!({ "guard": [">", map_len(), 0] })),
                    listener("Keyed", json!({ "key": ["if", [">", map_len(), 0], "row-a", "row-b"] }))
                ],
                "pages": [{ "name": "Home", "path": "/home", "traits": [{ "ref": "Src" }] }]
            }]
        })
    }

    /// A guest opened with `budget` (none: its host's), whose `STEP` runs kernel/step of `listener`'s delivery with
    /// `n` items in its payload.
    fn stepped(budget: Option<u64>, listener: &str, n: usize) -> serde_json::Value {
        let options = budget.map_or(json!({ "integrations": "live" }), |budget| json!({ "stepBudget": budget, "integrations": "live" }));
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "STEP", "effects": [
                ["set", "@entity.got", ["kernel/step", "@entity.guest", { "trait": listener, "from": "waiting", "delivery": { "at": 0 }, "payload": "@payload.body" }]]
            ] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        let program: Value = from_json_value(&json!({ "program": budgeted_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        let body: Value = from_json_value(&json!({ "body": { "items": (0..n).collect::<Vec<usize>>() } })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "STEP", body).unwrap();
        entity(&kernel)["got"].clone()
    }

    #[test]
    fn a_listen_guard_past_the_guests_step_budget_blocks_the_delivery_kernel_step_runs() {
        let got = stepped(Some(1_000), "Guarded", 5_000);
        assert_eq!((got["delivered"].as_bool(), got["fired"].as_bool()), (Some(false), Some(false)), "{got}");
    }

    #[test]
    fn control_the_same_listen_guard_within_the_guests_budget_delivers() {
        let got = stepped(Some(1_000), "Guarded", 10);
        assert_eq!((got["delivered"].as_bool(), got["to"].as_str()), (Some(true), Some("got")), "{got}");
    }

    #[test]
    fn control_a_guest_opened_with_no_step_budget_keeps_its_hosts() {
        let got = stepped(None, "Guarded", 5_000);
        assert_eq!(got["delivered"].as_bool(), Some(true), "{got}");
    }

    #[test]
    fn a_per_key_past_the_guests_step_budget_refuses_the_delivery_kernel_step_runs() {
        let got = stepped(Some(1_000), "Keyed", 5_000);
        assert_eq!(got["delivered"].as_bool(), Some(false), "{got}");
        assert_ne!(got["keyRequired"].as_bool(), Some(true), "the key did not resolve: {got}");
    }

    #[test]
    fn control_the_same_per_key_within_the_guests_budget_names_its_row() {
        let got = stepped(Some(1_000), "Keyed", 10);
        assert_eq!((got["keyRequired"].as_bool(), got["key"].as_str()), (Some(true), Some("row-a")), "{got}");
    }

    #[test]
    fn edge_a_step_budget_is_a_whole_number_above_zero() {
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "stepBudget": 0, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]));
        let program: Value = from_json_value(&json!({ "program": budgeted_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let refused = entity(&kernel)["refused"]["error"].to_string();
        assert!(refused.contains("`stepBudget`"), "{refused}");
    }
}

// EXEC-FIELD-4 inside a guest: the opener's program step is the opener's, so a guest session's signed-out viewer is
// refused a write no `@create anyone` opens, while the guest's own program step may write.
mod guest_anonymous_writes {
    use super::*;

    fn roster_guest() -> serde_json::Value {
        let writes = |event: &str, entity: &str| {
            json!({ "from": "idle", "to": "idle", "event": event, "effects": [
                ["persist", "create", entity, { "body": "hi" }, { "emit": { "success": "WROTE", "failure": "NOT_WRITTEN" } }]
            ] })
        };
        let outcomes = || json!([
            { "from": "idle", "to": "wrote", "event": "WROTE" },
            { "from": "idle", "to": "refused", "event": "NOT_WRITTEN" }
        ]);
        let mut composer = vec![writes("ADD_NOTE", "Note"), writes("ADD_TICKET", "Ticket")];
        composer.extend(outcomes().as_array().unwrap().iter().cloned());
        let mut booter = vec![writes("SEED", "Note")];
        booter.extend(outcomes().as_array().unwrap().iter().cloned());
        let states = json!([{ "name": "idle", "isInitial": true }, { "name": "wrote" }, { "name": "refused" }]);
        json!({
            "name": "Roster", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes",
                            "fields": [{ "name": "id", "type": "string" }, { "name": "body", "type": "string" }] },
                "auxiliaryEntities": [
                    { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    { "name": "Ticket", "persistence": "persistent", "collection": "tickets", "access_waivers": { "create_anyone": true }, "read_policy": true, "update_policy": true, "delete_policy": true,
                      "fields": [{ "name": "id", "type": "string" }, { "name": "body", "type": "string" }] }
                ],
                "traits": [
                    { "name": "Composer", "linkedEntity": "Note", "stateMachine": { "states": states, "transitions": composer } },
                    { "name": "Booter", "linkedEntity": "Note", "stateMachine": { "states": states, "transitions": booter } }
                ],
                "pages": [
                    { "name": "Start", "path": "/", "traits": [{ "ref": "Composer" }] },
                    { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Booter" }] }
                ]
            }]
        })
    }

    /// An opener whose trait is a `boot` trait, stepped in the program session.
    fn boot_opener_over(guest: serde_json::Value, transitions: serde_json::Value) -> Arc<RuntimeKernel> {
        boot_opener_stating(guest, transitions, false)
    }

    fn stated_program(trait_def: &mut serde_json::Value) {
        trait_def["config"] = json!({ "stepOwner": { "type": "string", "default": "program" } });
    }

    /// [`boot_opener_over`] whose opener, with `program`, states `stepOwner: program`, so its steps are the program's.
    fn boot_opener_stating(guest: serde_json::Value, transitions: serde_json::Value, program: bool) -> Arc<RuntimeKernel> {
        let mut all = vec![
            open_transition(),
            json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] }),
            json!({ "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] }),
            json!({ "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }),
        ];
        all.extend(transitions.as_array().unwrap().iter().cloned());
        let mut host = json!({
            "name": "Host", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": all } }],
                "pages": [{ "name": "Bg","path": "", "protocol": "boot", "traits": [{ "ref": "Opener" }] }]
            }]
        });
        if program {
            stated_program(&mut host["orbitals"][0]["traits"][0]);
        }
        let schema: OrbitalSchema = from_json_value(&host).unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        assert!(kernel.program_wide("Opener"), "the opener steps in the program session");
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        kernel
    }

    /// `trait.event` dispatched into the guest (in `session`, else its program session): the state the guest's trait ends in.
    fn native(address: &str, session: Option<&str>) -> serde_json::Value {
        native_stating(address, session, false)
    }

    fn native_stating(address: &str, session: Option<&str>, program: bool) -> serde_json::Value {
        let mut options = json!({ "guest": "@entity.guest", "emit": emit() });
        if let Some(session) = session {
            options["session"] = json!(session);
        }
        let asks = json!([{ "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", address, {}, options]] }]);
        let kernel = boot_opener_stating(roster_guest(), asks, program);
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "ASK", Value::Null).unwrap();
        let after = entity(&kernel);
        let trait_name = address.split('.').nth(1).unwrap_or_default();
        assert!(after["refused"].is_null(), "{after}");
        after["got"]["states"][trait_name].clone()
    }

    #[test]
    fn a_guest_sessions_signed_out_viewer_is_refused_a_write_although_the_opener_is_a_program_step() {
        assert_eq!(native("Main.Composer.ADD_NOTE", Some("visitor")), "refused");
    }

    #[test]
    fn control_create_anyone_opens_the_same_viewers_write() {
        assert_eq!(native("Main.Composer.ADD_TICKET", Some("visitor")), "wrote");
    }

    /// [`roster_guest`] whose boot page's `Booter`, routed page `/`'s `Composer` and page `/second`'s `Poster` each
    /// write a Note as they mount.
    fn seeding_guest() -> serde_json::Value {
        let mut guest = roster_guest();
        let init = json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": [
            ["persist", "create", "Note", { "body": "hi" }, { "emit": { "success": "WROTE", "failure": "NOT_WRITTEN" } }]
        ] });
        let orbital = &mut guest["orbitals"][0];
        let traits = orbital["traits"].as_array_mut().unwrap();
        for seeded in traits.iter_mut() {
            seeded["stateMachine"]["transitions"].as_array_mut().unwrap().push(init.clone());
        }
        let mut poster = traits[0].clone();
        poster["name"] = json!("Poster");
        traits.push(poster);
        orbital["pages"].as_array_mut().unwrap().push(json!({ "name": "Second", "path": "/second", "traits": [{ "ref": "Poster" }] }));
        guest
    }

    /// The guest [`seeding_guest`] as a visitor's run of the opener leaves it, signed in there as `subject` when one is
    /// named: opened on `/`, then, with `navigate`, taken to `/second`.
    fn visited(subject: Option<&str>, navigate: bool) -> Arc<RuntimeKernel> {
        let kernel = opener(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "NAV", "effects": [["program/navigate", { "guest": "@entity.guest", "route": "/second" }, { "emit": emit() }]] }
        ]));
        if let Some(subject) = subject {
            kernel.host_turn(Some("visitor")).bind_test_identity(from_json_value(&json!({ "id": subject })).unwrap());
        }
        let program: Value = from_json_value(&json!({ "program": seeding_guest() })).unwrap();
        // The turn's session, not the reply's tab, is who the opener's step runs as.
        crate::support::door::run(&kernel.host_turn(Some("visitor")), "Opener", None, "GO", program).unwrap();
        if navigate {
            crate::support::door::run(&kernel.host_turn(Some("visitor")), "Opener", None, "NAV", Value::Null).unwrap();
        }
        let after = entity_in(&kernel, "visitor");
        assert!(after["refused"].is_null(), "{after}");
        let handle = after["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {after}"));
        kernel.guest_kernel(handle).expect("the guest is open")
    }

    fn state_in(guest: &RuntimeKernel, trait_name: &str) -> String {
        guest.program_turn().snapshot_trait(trait_name, None).state.to_string()
    }

    #[test]
    fn a_signed_out_visitors_open_is_refused_the_routed_pages_write_and_the_boot_page_still_writes() {
        let guest = visited(None, false);
        assert_eq!(state_in(&guest, "Composer"), "refused");
        assert_eq!(state_in(&guest, "Booter"), "wrote");
    }

    #[test]
    fn control_a_signed_in_visitors_open_writes_both() {
        let guest = visited(Some("ana"), false);
        assert_eq!(state_in(&guest, "Composer"), "wrote");
        assert_eq!(state_in(&guest, "Booter"), "wrote");
    }

    // EXEC-FIELD-1, EXEC-FIELD-4: only a `boot` trait's mount is the program acting; a page trait's, in a signed-out
    // program session, is anonymous whoever opened it.
    #[test]
    fn control_an_open_no_one_asked_mounts_in_the_signed_out_program_session() {
        let kernel = boot_opener_over(seeding_guest(), json!([]));
        let after = entity(&kernel);
        let guest = kernel.guest_kernel(after["guest"].as_str().unwrap()).expect("the guest is open");
        assert_eq!(state_in(&guest, "Composer"), "refused");
        assert_eq!(state_in(&guest, "Booter"), "wrote");
    }

    #[test]
    fn a_signed_out_visitors_navigate_is_refused_the_pages_write() {
        assert_eq!(state_in(&visited(None, true), "Poster"), "refused");
    }

    #[test]
    fn control_a_signed_in_visitors_navigate_writes() {
        assert_eq!(state_in(&visited(Some("ana"), true), "Poster"), "wrote");
    }

    // No one asked, so no viewer is entered: the mount reads the guest program session's own identity, which an
    // anonymous viewer entered for the turn would have replaced.
    #[test]
    fn control_a_navigate_no_one_asked_mounts_in_the_guests_own_program_session() {
        let kernel = boot_opener_over(seeding_guest(), json!([
            { "from": "idle", "to": "idle", "event": "NAV", "effects": [["program/navigate", { "guest": "@entity.guest", "route": "/second" }, { "emit": emit() }]] }
        ]));
        let after = entity(&kernel);
        let guest = kernel.guest_kernel(after["guest"].as_str().unwrap()).expect("the guest is open");
        guest.program_turn().bind_test_identity(from_json_value(&json!({ "id": "p" })).unwrap());
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "NAV", Value::Null).unwrap();
        assert_eq!(state_in(&guest, "Poster"), "wrote");
    }

    // EXEC-FIELD-1: a host program step's own dispatch into its guest's `boot` trait is a program-session step.
    #[test]
    fn a_signed_out_host_programs_dispatch_into_its_guests_boot_trait_is_a_program_step() {
        assert_eq!(native_stating("Main.Booter.SEED", None, true), "wrote");
    }

    /// [`roster_guest`] whose `Note` rows only a program-session step creates.
    fn server_create_guest() -> serde_json::Value {
        let mut guest = roster_guest();
        let note = guest["orbitals"][0]["entity"].as_object_mut().unwrap();
        note.remove("create_policy");
        note.insert("access_waivers".to_string(), json!({ "create_server": "the program's own rows" }));
        guest
    }

    fn seed_booter(event: &str) -> serde_json::Value {
        json!({ "from": "idle", "to": "idle", "event": event, "effects": [["program/dispatch", "Main.Booter.SEED", {}, { "guest": "@entity.guest", "emit": emit() }]] })
    }

    /// `Booter`'s state after the boot opener's `ASK` steps in the program session, signed in as `program_subject` when
    /// one is named.
    fn booter_seeded_by_boot_opener(program_subject: Option<&str>) -> serde_json::Value {
        // Signed out, the opener states it is the program; signed in, it states nothing and acts as its viewer.
        let kernel = boot_opener_stating(server_create_guest(), json!([seed_booter("ASK")]), program_subject.is_none());
        if let Some(subject) = program_subject {
            kernel.program_turn().bind_test_identity(from_json_value(&json!({ "id": subject })).unwrap());
        }
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "ASK", Value::Null).unwrap();
        let after = entity(&kernel);
        assert!(after["refused"].is_null(), "{after}");
        after["got"]["states"]["Booter"].clone()
    }

    /// `Booter`'s state after a client session's `asks` run of a route opener, signed in as `subject` when one is named.
    fn booter_seeded_for_a_visitor(subject: Option<&str>, asks: serde_json::Value) -> serde_json::Value {
        let mut transitions = vec![open_transition()];
        transitions.extend(asks.as_array().unwrap().iter().cloned());
        let kernel = opener(serde_json::Value::Array(transitions));
        if let Some(subject) = subject {
            kernel.host_turn(Some("visitor")).bind_test_identity(from_json_value(&json!({ "id": subject })).unwrap());
        }
        let program: Value = from_json_value(&json!({ "program": server_create_guest() })).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("visitor")), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("visitor")), "Opener", None, "ASK", Value::Null).unwrap();
        let after = entity_in(&kernel, "visitor");
        assert!(after["refused"].is_null(), "{after}");
        after["got"]["states"]["Booter"].clone()
    }

    #[test]
    fn a_signed_out_host_programs_create_server_write_into_its_guest_succeeds() {
        assert_eq!(booter_seeded_by_boot_opener(None), "wrote");
    }

    #[test]
    fn a_signed_in_host_program_sessions_dispatch_into_a_guest_acts_as_its_viewer() {
        assert_eq!(booter_seeded_by_boot_opener(Some("p")), "refused");
    }

    // A client session reaches only a guest it opened, so its own dispatch is driven over its own guest.
    #[test]
    fn a_client_sessions_own_dispatch_into_a_guest_is_never_the_program() {
        assert_eq!(booter_seeded_for_a_visitor(Some("ana"), json!([seed_booter("ASK")])), "refused");
    }

    #[test]
    fn a_client_asked_opener_steps_dispatch_into_a_guest_is_judged_as_that_visitor() {
        assert_eq!(booter_seeded_for_a_visitor(None, json!([seed_booter("ASK")])), "refused");
    }

    #[test]
    fn a_client_asked_opener_steps_continuation_into_a_guest_keeps_the_visitor() {
        let asks = json!([
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "Main.Composer.ADD_TICKET", {}, { "guest": "@entity.guest", "emit": { "success": "CHAIN", "failure": "REFUSED" } }]] },
            seed_booter("CHAIN")
        ]);
        assert_eq!(booter_seeded_for_a_visitor(None, asks), "refused");
    }

    #[test]
    fn control_create_anyone_opens_the_opener_programs_dispatch() {
        assert_eq!(native("Main.Composer.ADD_TICKET", None), "wrote");
    }

    #[test]
    fn control_the_guests_own_program_step_writes() {
        let mut guest = roster_guest();
        guest["orbitals"][0]["traits"][1]["stateMachine"]["transitions"].as_array_mut().unwrap().push(
            json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                ["persist", "create", "Note", { "body": "hi" }, { "emit": { "success": "WROTE", "failure": "NOT_WRITTEN" } }]
            ] }),
        );
        let kernel = boot_opener_over(guest, json!([]));
        let after = entity(&kernel);
        let handle = after["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {after}"));
        let opened = kernel.guest_kernel(handle).expect("the guest is open");
        assert_eq!(opened.program_turn().snapshot_trait("Booter", None).state.to_string(), "wrote");
    }

    // A host's `program/dispatch` naming no session runs in the guest's program session, whichever session the opener
    // runs in: the opener's session is the host's, never one of the guest's (EXEC-IDENTITY-3; project-friday-m1-2's
    // sign-in was refused "not-program-session" when a viewer-session opener's dispatch ran under that session).
    #[test]
    fn a_viewer_session_openers_dispatch_naming_no_session_runs_in_the_guests_program_session() {
        let guest = json!({
            "name": "Signer", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
                "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Signer", "linkedEntity": "Person", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "out" }, { "name": "refused" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "OUT", "effects": [["identity/sign-out", "tab-9", { "emit": { "success": "OUT_OK", "failure": "OUT_FAIL" } }]] },
                        { "from": "idle", "to": "out", "event": "OUT_OK" },
                        { "from": "idle", "to": "refused", "event": "OUT_FAIL" }
                    ] } }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Signer" }] }]
            }]
        });
        let all = vec![
            open_transition(),
            json!({ "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] }),
            json!({ "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] }),
            json!({ "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }),
            json!({ "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "Main.Signer.OUT", {}, { "guest": "@entity.guest", "emit": emit() }]] }),
        ];
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "Host", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": all } }],
                "pages": [{ "name": "Tab", "path": "/", "traits": [{ "ref": "Opener" }] }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.register_schema(schema).unwrap();
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("tab-1")), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("tab-1")), "Opener", None, "ASK", Value::Null).unwrap();
        let after = entity_in(&kernel, "tab-1");
        assert!(after["refused"].is_null(), "{after}");
        assert_eq!(after["got"]["states"]["Signer"], "out", "{after}");
    }

    /// The answer of a `kernel/submit` commit stepping the guest's `trait` on `event` in `session` (else its program session).
    fn committed(trait_name: &str, event: &str, session: Option<&str>) -> serde_json::Value {
        committed_over(roster_guest(), trait_name, event, session)
    }

    fn committed_over(guest: serde_json::Value, trait_name: &str, event: &str, session: Option<&str>) -> serde_json::Value {
        let mut request = json!({ "trait": trait_name, "from": "idle", "event": event, "payload": {} });
        if let Some(session) = session {
            request["session"] = json!(session);
        }
        let kernel = boot_opener_over(guest, json!([
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.got", "@payload"]] }
        ]));
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "ASK", Value::Null).unwrap();
        let after = entity(&kernel);
        assert!(after["refused"].is_null(), "{after}");
        after["got"].clone()
    }

    const REFUSAL: &str = "the anonymous viewer may not write `Note` rows";

    #[test]
    fn a_committed_guest_step_of_a_signed_out_viewer_is_refused_the_write_alike() {
        let answer = committed("Composer", "ADD_NOTE", Some("visitor"));
        assert!(answer.to_string().contains(REFUSAL), "{answer}");
    }

    /// The answer of `kernel/submit` committing the guest's `Booter.SEED` for a visitor's run of the opener, signed in
    /// there as `subject` when one is named.
    fn committed_by_a_visitor(subject: Option<&str>) -> serde_json::Value {
        let request = json!({ "trait": "Booter", "from": "idle", "event": "SEED", "payload": {} });
        let kernel = opener_granted(json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["kernel/submit", "@entity.guest", [{ "commit": request }], { "emit": { "success": "KEPT", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "KEPT", "effects": [["set", "@entity.got", "@payload"]] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }));
        if let Some(subject) = subject {
            kernel.host_turn(Some("visitor")).bind_test_identity(from_json_value(&json!({ "id": subject })).unwrap());
        }
        let program: Value = from_json_value(&json!({ "program": roster_guest() })).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("visitor")), "Opener", None, "GO", program).unwrap();
        crate::support::door::run(&kernel.host_turn(Some("visitor")), "Opener", None, "ASK", Value::Null).unwrap();
        let after = entity_in(&kernel, "visitor");
        assert!(after["refused"].is_null(), "{after}");
        after["got"].clone()
    }

    #[test]
    fn a_signed_out_visitors_committed_step_naming_no_session_is_refused_the_write() {
        let answer = committed_by_a_visitor(None);
        assert!(answer.to_string().contains(REFUSAL), "{answer}");
    }

    #[test]
    fn control_a_signed_in_visitors_committed_step_naming_no_session_writes() {
        let answer = committed_by_a_visitor(Some("ana"));
        assert!(!answer.to_string().contains(REFUSAL), "{answer}");
        assert_eq!(answer["value"]["answers"][0]["step"]["fired"], true, "{answer}");
    }

    #[test]
    fn control_a_committed_guest_program_step_writes() {
        let mut guest = roster_guest();
        stated_program(&mut guest["orbitals"][0]["traits"][1]);
        let answer = committed_over(guest, "Booter", "SEED", None);
        assert!(!answer.to_string().contains(REFUSAL), "{answer}");
        assert_eq!(answer["value"]["answers"][0]["step"]["fired"], true, "{answer}");
    }
}

// P-058 parity, a test-only served guest (owner 2026-12-01): `program/open { serve: true }` records the guest's messages
// as the one scheduler runs them, and `program/inputs { guest, schedule: true }` answers them in order (EXEC-CONC-7).
// Only a replay kernel may open one.
mod served_guest {
    use super::*;

    /// `Src` (one instance per session, on /home) emits SENT { tag }; `Keyed` (a boot trait, one row per tag across
    /// sessions) counts each SENT on the row its tag names.
    fn shared_row_guest() -> serde_json::Value {
        json!({
            "name": "Served",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
                "traits": [
                    { "name": "Src", "linkedEntity": "Cell",
                      "emits": [{ "event": "SENT", "payloadSchema": [{ "name": "tag", "type": "string" }] }],
                      "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SEND", "effects": [["emit", "SENT", { "tag": "@payload.tag" }]] }] } },
                    { "name": "Keyed", "linkedEntity": "Cell",
                      "listens": [{ "event": "SENT", "triggers": "GOT", "source": { "kind": "trait", "trait": "Src" }, "key": "@payload.tag" }],
                      "stateMachine": {
                        "states": [{ "name": "open", "isInitial": true }],
                        "transitions": [{ "from": "open", "to": "open", "event": "GOT", "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }] } }
                ],
                "pages": [
                    { "name": "Home", "path": "/home", "traits": [{ "ref": "Src" }] },
                    { "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "Keyed" }] }
                ]
            }]
        })
    }

    fn replay_config() -> KernelConfig {
        KernelConfig { test_hosts: true, ..KernelConfig::new(crate::support::SCHEDULER) }
    }

    /// The guest opened with `options` under an opener on `config`, SEND { tag: "ra" } dispatched in s1 and then in s2,
    /// and its recorded schedule read: each SEND's answer, and `{ got, refused }` of the read.
    fn two_sessions(mut options: serde_json::Value, config: KernelConfig) -> (Vec<serde_json::Value>, serde_json::Value) {
        options["integrations"] = json!("live");
        let send = |session: &str| json!(["program/dispatch", "G.Src.SEND", { "tag": "ra" }, { "guest": "@entity.guest", "session": session, "emit": emit() }]);
        let kernel = opener_configured(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "S1", "effects": [send("s1")] },
            { "from": "idle", "to": "idle", "event": "S2", "effects": [send("s2")] },
            { "from": "idle", "to": "idle", "event": "SCHEDULE", "effects": [
                ["program/inputs", { "guest": "@entity.guest", "schedule": true, "emit": emit() }]
            ] }
        ]), json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] }), config);
        let program: Value = from_json_value(&json!({ "program": shared_row_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        let opened = if options["serve"] == true {
            run(&kernel, "SCHEDULE")["got"]["schedule"].as_array().map_or(0, |ran| ran.iter().filter(|point| point["kind"] == "dispatch").count())
        } else {
            0
        };
        let answers = ["S1", "S2"]
            .iter()
            .map(|event| {
                let after = run(&kernel, event);
                assert!(after["refused"].is_null(), "{event}: {after}");
                after["got"].clone()
            })
            .collect();
        let read = run(&kernel, "SCHEDULE");
        (answers, json!({ "got": read["got"]["schedule"], "refused": read["refused"], "opened": opened }))
    }

    /// Each recorded message as (kind, what): the mailbox label is left out, as which scheduler kernel a session or row
    /// hashes to is not fixed across processes.
    fn messages(schedule: &serde_json::Value) -> Vec<(serde_json::Value, serde_json::Value)> {
        schedule["got"].as_array().map(|ran| ran.iter().map(|point| (point["kind"].clone(), point["what"].clone())).collect()).unwrap_or_default()
    }

    #[test]
    fn a_served_guest_runs_each_dispatch_as_its_owners_message_and_answers_the_schedule_that_ran() {
        let (answers, schedule) = two_sessions(json!({ "serve": true }), replay_config());
        assert!(schedule["refused"].is_null(), "{schedule}");
        let ran = schedule["got"].as_array().cloned().unwrap_or_default();
        let opened = schedule["opened"].as_u64().unwrap_or_default() as usize;
        assert_eq!(ran.iter().filter(|point| point["kind"] == "dispatch").count(), opened + 2, "each SEND is one dispatch message after the open's own mount messages: {schedule}");
        assert!(
            ran.iter().all(|point| point["mailbox"].as_str().is_some_and(|mailbox| mailbox == "program" || mailbox.starts_with("scheduler-"))),
            "{schedule}"
        );
        let (in_place, _) = two_sessions(json!({}), replay_config());
        assert_eq!(answers, in_place, "the served guest answered otherwise than the same guest run in place");
    }

    #[test]
    fn the_same_schedule_twice_gives_the_same_answers_and_the_same_messages() {
        let first = two_sessions(json!({ "serve": true }), replay_config());
        let second = two_sessions(json!({ "serve": true }), replay_config());
        assert_eq!(first.0, second.0);
        assert!(!messages(&first.1).is_empty(), "{}", first.1);
        assert_eq!(messages(&first.1), messages(&second.1));
    }

    #[test]
    fn control_a_guest_opened_without_serve_runs_in_place_and_has_no_schedule() {
        let (answers, schedule) = two_sessions(json!({}), replay_config());
        assert_eq!(answers.len(), 2);
        let refused = schedule["refused"]["error"].as_str().unwrap_or_default().to_string();
        assert!(refused.contains("serve: true"), "{schedule}");
    }

    #[test]
    fn a_snapshot_restore_of_a_guest_runs_on_the_guests_own_turn() {
        let kernel = opener_configured(
            json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "serve": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "SEAL", "effects": [
                    ["kernel/submit", "@entity.guest", [{ "snapshot": true }, { "restore": { "snapshot": "snapshot-1" } }], { "emit": emit() }]
                ] },
                { "from": "idle", "to": "idle", "event": "SCHEDULE", "effects": [
                    ["program/inputs", { "guest": "@entity.guest", "schedule": true, "emit": emit() }]
                ] }
            ]),
            json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }] }),
            replay_config(),
        );
        let program: Value = from_json_value(&json!({ "program": shared_row_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        let host_runs = || {
            let read = run(&kernel, "SCHEDULE");
            read["got"]["schedule"].as_array().expect("a schedule").iter().filter(|point| point["kind"] == "host-run").count()
        };
        let before = host_runs();
        assert_eq!(host_runs(), before, "control: a read writes nothing in the guest");
        let sealed = run(&kernel, "SEAL");
        assert!(sealed["refused"].is_null(), "{sealed}");
        assert_eq!(sealed["got"]["failed"], serde_json::Value::Null, "{sealed}");
        assert_eq!(host_runs(), before + 2, "the snapshot and the restore are each a message of the guest");
    }

    /// A served guest whose `S1` sends in session s1 and whose other events submit commands; `SCHEDULE` reads what ran.
    fn owner_turns_opener() -> Arc<RuntimeKernel> {
        let submit = |command: serde_json::Value| json!([["kernel/submit", "@entity.guest", [command], { "emit": emit() }]]);
        let commit = json!({ "commit": { "trait": "Src", "from": "idle", "event": "SEND", "payload": { "tag": "rb" }, "session": "s1" } });
        let unnamed = json!({ "commit": { "trait": "Src", "from": "idle", "event": "SEND", "payload": { "tag": "rc" } } });
        let kernel = opener_configured(
            json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "serve": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "S1", "effects": [["program/dispatch", "G.Src.SEND", { "tag": "ra" }, { "guest": "@entity.guest", "session": "s1", "emit": emit() }]] },
                { "from": "idle", "to": "idle", "event": "SEAL", "effects": [
                    ["kernel/submit", "@entity.guest", [{ "snapshot": true }, { "restore": { "snapshot": "snapshot-1" } }], { "emit": emit() }]
                ] },
                { "from": "idle", "to": "idle", "event": "MOUNT", "effects": submit(json!({ "mount": { "route": "/home" } })) },
                { "from": "idle", "to": "idle", "event": "MOUNT_S1", "effects": submit(json!({ "mount": { "route": "/home", "session": "s1" } })) },
                { "from": "idle", "to": "idle", "event": "STEP_S1", "effects": submit(commit) },
                { "from": "idle", "to": "idle", "event": "STEP", "effects": submit(unnamed) },
                { "from": "idle", "to": "idle", "event": "CLOCK", "effects": [["clock/submit", "@payload.cmds", { "emit": emit() }]] },
                { "from": "idle", "to": "idle", "event": "SCHEDULE", "effects": [
                    ["program/inputs", { "guest": "@entity.guest", "schedule": true, "emit": emit() }]
                ] }
            ]),
            json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }], "clock": [{ "target": "deadline", "kinds": ["arm"] }], "proc": [{ "target": "mailbox", "kinds": ["post"] }] }),
            replay_config(),
        );
        let program: Value = from_json_value(&json!({ "program": shared_row_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        kernel
    }

    /// How many `kind` messages the guest has run in its program's mailbox, and in its other processes' (a session's or
    /// a row's: the record names a mailbox by where it ran, `program` or `scheduler-<n>`).
    fn runs_by_mailbox(kernel: &RuntimeKernel, kind: &str) -> (usize, usize) {
        let read = run(kernel, "SCHEDULE");
        let ran = read["got"]["schedule"].as_array().expect("a schedule");
        let program = ran.iter().filter(|point| point["kind"] == kind && point["mailbox"] == "program").count();
        let others = ran
            .iter()
            .filter(|point| point["kind"] == kind && point["mailbox"].as_str().is_some_and(|mailbox| mailbox.starts_with("scheduler-")))
            .count();
        (program, others)
    }

    fn host_runs_by_owner(kernel: &RuntimeKernel) -> (usize, usize) {
        runs_by_mailbox(kernel, "host-run")
    }

    /// How many `kind` messages `process` has run in the guest.
    fn runs_of(kernel: &RuntimeKernel, kind: &str, process: &str) -> usize {
        let read = run(kernel, "SCHEDULE");
        read["got"]["schedule"].as_array().expect("a schedule").iter().filter(|point| point["kind"] == kind && point["process"] == process).count()
    }

    #[test]
    fn a_schedule_entry_names_the_session_process_that_ran_it() {
        let (_, schedule) = two_sessions(json!({ "serve": true }), replay_config());
        let opened = schedule["opened"].as_u64().unwrap_or_default() as usize;
        let ran = schedule["got"].as_array().cloned().unwrap_or_default();
        let sent: Vec<_> = ran.iter().filter(|point| point["kind"] == "dispatch").skip(opened).map(|point| point["process"].clone()).collect();
        assert_eq!(sent, [json!("session-trait:Src@s1"), json!("session-trait:Src@s2")], "{schedule}");
    }

    #[test]
    fn control_a_schedule_entry_of_the_programs_own_message_names_program() {
        let kernel = owner_turns_opener();
        let before = runs_of(&kernel, "dispatch", "program");
        submitted(&kernel, "STEP");
        assert_eq!(runs_of(&kernel, "dispatch", "program"), before + 1);
    }

    /// `event` run on the opener, answered without a refusal or a failed command.
    fn submitted(kernel: &RuntimeKernel, event: &str) {
        let after = run(kernel, event);
        assert!(after["refused"].is_null(), "{event}: {after}");
        assert!(after["got"]["failed"].is_null(), "{event}: {after}");
    }

    #[test]
    fn a_snapshot_restore_writes_each_sessions_records_in_that_sessions_turn() {
        let kernel = owner_turns_opener();
        run(&kernel, "S1");
        let owners = |kernel: &RuntimeKernel| (runs_of(kernel, "host-run", "session:s1"), runs_of(kernel, "host-run", "Keyed#ra"));
        let before = owners(&kernel);
        submitted(&kernel, "SEAL");
        assert_eq!(owners(&kernel), (before.0 + 2, before.1 + 2), "s1's record and its keyed row's are each copied and put back by their own messages");
    }

    #[test]
    fn control_a_snapshot_restore_of_a_guest_with_no_session_posts_to_no_session() {
        let kernel = owner_turns_opener();
        let before = host_runs_by_owner(&kernel).1;
        submitted(&kernel, "SEAL");
        assert_eq!(host_runs_by_owner(&kernel).1, before);
    }

    #[test]
    fn a_mount_naming_a_session_records_its_page_in_that_sessions_turn() {
        let kernel = owner_turns_opener();
        let before = runs_of(&kernel, "host-run", "session:s1");
        submitted(&kernel, "MOUNT_S1");
        assert_eq!(runs_of(&kernel, "host-run", "session:s1"), before + 1);
    }

    #[test]
    fn control_a_mount_naming_no_session_is_the_guest_programs_message() {
        let kernel = owner_turns_opener();
        let before = host_runs_by_owner(&kernel);
        submitted(&kernel, "MOUNT");
        assert_eq!(host_runs_by_owner(&kernel), (before.0 + 1, before.1));
    }

    #[test]
    fn a_committed_step_naming_a_session_is_that_sessions_message() {
        let kernel = owner_turns_opener();
        let before = runs_of(&kernel, "dispatch", "session-trait:Src@s1");
        submitted(&kernel, "STEP_S1");
        assert_eq!(runs_of(&kernel, "dispatch", "session-trait:Src@s1"), before + 1);
    }

    #[test]
    fn control_a_committed_step_naming_no_session_is_the_guest_programs_message() {
        let kernel = owner_turns_opener();
        let before = runs_by_mailbox(&kernel, "dispatch");
        submitted(&kernel, "STEP");
        assert_eq!(runs_by_mailbox(&kernel, "dispatch"), (before.0 + 1, before.1));
    }

    fn arm(kernel: &RuntimeKernel, guest: Option<serde_json::Value>, trait_name: &str) {
        let mut arm = json!({ "key": "nudge", "at": 9_000_000_000_000_u64, "trait": trait_name, "event": "SEND" });
        if let Some(guest) = guest {
            arm["guest"] = guest;
        }
        let payload: Value = from_json_value(&json!({ "cmds": [{ "arm": arm }] })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "CLOCK", payload).unwrap();
        let after = entity(kernel);
        assert!(after["refused"].is_null(), "{after}");
        assert!(after["got"]["failed"].is_null(), "{after}");
        assert_eq!(after["got"]["answers"][0]["armed"], "nudge", "{after}");
    }

    #[test]
    fn a_clock_command_on_a_guest_runs_in_the_guests_turn() {
        let kernel = owner_turns_opener();
        let before = host_runs_by_owner(&kernel);
        arm(&kernel, Some(entity(&kernel)["guest"].clone()), "Src");
        assert_eq!(host_runs_by_owner(&kernel), (before.0 + 1, before.1));
    }

    #[test]
    fn control_a_clock_command_on_the_openers_own_table_posts_nothing_to_the_guest() {
        let kernel = owner_turns_opener();
        let before = host_runs_by_owner(&kernel);
        arm(&kernel, None, "Opener");
        assert_eq!(host_runs_by_owner(&kernel), before);
    }

    #[test]
    fn edge_serve_is_refused_outside_a_replay_kernel() {
        let kernel = opener(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "serve": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]));
        let program: Value = from_json_value(&json!({ "program": shared_row_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let after = entity(&kernel);
        assert!(after["guest"].is_null(), "{after}");
        assert!(after["refused"]["error"].as_str().is_some_and(|error| error.contains("test-only")), "{after}");
    }

    #[test]
    fn edge_serve_is_true_or_false() {
        let (answers, _) = two_sessions(json!({ "serve": false }), replay_config());
        assert_eq!(answers.len(), 2);
        let kernel = opener_configured(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "serve": "yes", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] }
        ]), serde_json::Value::Null, replay_config());
        let program: Value = from_json_value(&json!({ "program": shared_row_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["refused"]["error"].as_str().is_some_and(|error| error.contains("`serve`")), "{}", entity(&kernel));
    }
}

/// EXEC-CONC-7: a guest is addressed by the session that opened it. No program here hands a handle across sessions, so
/// the handle is given in a payload, as a session that learned it by any route would present it.
fn opened_in_session(session: &str) -> (Arc<RuntimeKernel>, String) {
    let kernel = opener(json!([
        open_transition(),
        { "from": "idle", "to": "idle", "event": "ADD_BY_HANDLE", "effects": [
            ["program/dispatch", "Diary.DiaryList.ADD", { "text": "hello" }, { "guest": "@payload.guest", "emit": emit() }]
        ] }
    ]));
    let turn = kernel.host_turn(Some(session));
    let payload = from_json_value(&json!({ "program": guest() })).unwrap();
    crate::support::door::run(&turn, "Opener", None, "GO", payload).unwrap();
    let handle = entity_in(&kernel, session)["guest"].as_str().unwrap_or_default().to_string();
    (kernel, handle)
}

fn add_as(kernel: &RuntimeKernel, session: &str, handle: &str) -> serde_json::Value {
    let turn = kernel.host_turn(Some(session));
    let payload = from_json_value(&json!({ "guest": handle })).unwrap();
    crate::support::door::run(&turn, "Opener", None, "ADD_BY_HANDLE", payload).unwrap();
    entity_in(kernel, session)
}

#[test]
fn a_session_cannot_dispatch_into_a_guest_another_session_opened() {
    let (kernel, handle) = opened_in_session("ana");
    assert!(!handle.is_empty(), "control: ana opened a guest");
    let after = add_as(&kernel, "ben", &handle);
    assert_eq!(after["refused"]["kind"], json!("denied"), "{after}");
    assert!(after["refused"]["error"].as_str().is_some_and(|e| e.contains("belongs to the session that opened it")), "{after}");
    assert!(after.get("got").is_none_or(serde_json::Value::is_null), "ben's dispatch reached the guest: {after}");
}

#[test]
fn the_opener_can() {
    let (kernel, handle) = opened_in_session("ana");
    let after = add_as(&kernel, "ana", &handle);
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert_eq!(after["got"]["states"]["DiaryList"], "ready", "{after}");
}

#[test]
fn a_session_cannot_follow_a_guest_another_session_opened() {
    let (kernel, handle) = opened_in_session("ana");
    let ben = kernel.host_turn(Some("ben"));
    let refused = ben.follow_guest(&handle);
    assert!(refused.as_ref().is_err_and(|e| e.contains("belongs to the session that opened it")), "{refused:?}");
    let streamed = ben.guest_live_source(&handle, &Default::default()).err();
    assert!(streamed.as_ref().is_some_and(|e| e.contains("belongs to the session that opened it")), "{streamed:?}");
}

#[test]
fn control_the_opener_follows_its_guest() {
    let (kernel, handle) = opened_in_session("ana");
    let ana = kernel.host_turn(Some("ana"));
    assert_eq!(ana.follow_guest(&handle), Ok(()));
    assert!(ana.guest_live_source(&handle, &Default::default()).is_ok());
}

/// A guest the program's own step opened has no opener session: the program's steps follow it, no session does.
#[test]
fn edge_a_program_owned_guest_is_followed_by_the_programs_steps_only() {
    let kernel = opener(json!([open_transition()]));
    let payload = from_json_value(&json!({ "program": guest() })).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", payload).unwrap();
    let handle = entity(&kernel)["guest"].as_str().unwrap_or_default().to_string();
    assert_eq!(kernel.program_turn().follow_guest(&handle), Ok(()));
    let refused = kernel.host_turn(Some("ben")).follow_guest(&handle);
    assert!(refused.as_ref().is_err_and(|e| e.contains("belongs to the session that opened it")), "{refused:?}");
}

/// `ana`'s guest, under an opener whose events step, list and hold it by the handle their payload names.
fn handled_in_session() -> (Arc<RuntimeKernel>, String) {
    let request = json!({ "trait": "DiaryList", "from": "ready", "event": "ADD", "payload": { "text": "hello" } });
    let kernel = opener_granted(
        json!([
            open_transition(),
            { "from": "idle", "to": "idle", "event": "STEP_BY_HANDLE", "effects": [["set", "@entity.got", ["kernel/step", "@payload.guest", request]]] },
            { "from": "idle", "to": "idle", "event": "TABLE_BY_HANDLE", "effects": [["set", "@entity.got", ["proc/table", { "guest": "@payload.guest" }]]] },
            { "from": "idle", "to": "idle", "event": "HOLD_BY_HANDLE", "effects": [["proc/submit",
                [{ "hold": { "id": "program", "guest": "@payload.guest" } }, { "release": { "id": "program", "guest": "@payload.guest" } }],
                { "emit": emit() }]] }
        ]),
        json!({ "kernel": [{ "target": "guest", "kinds": ["step"] }], "proc": [
            { "target": "introspect", "kinds": ["read"] }, { "target": "mailbox", "kinds": ["hold", "release"] }] }),
    );
    let payload = from_json_value(&json!({ "program": guest() })).unwrap();
    crate::support::door::run(&kernel.host_turn(Some("ana")), "Opener", None, "GO", payload).unwrap();
    let handle = entity_in(&kernel, "ana")["guest"].as_str().unwrap_or_default().to_string();
    assert!(!handle.is_empty(), "control: ana opened a guest");
    (kernel, handle)
}

/// What `session` sees after `event` on `handle`: its opener row and the dispatch's failures.
fn by_handle(kernel: &RuntimeKernel, session: &str, event: &str, handle: &str) -> (serde_json::Value, String) {
    let payload = from_json_value(&json!({ "guest": handle })).unwrap();
    let outcomes = crate::support::door::run(&kernel.host_turn(Some(session)), "Opener", None, event, payload).unwrap();
    let failures = format!("{:?}", outcomes.iter().filter_map(|(_, hop)| hop.failure.clone()).collect::<Vec<_>>());
    (entity_in(kernel, session), failures)
}

#[test]
fn q5_another_session_cannot_step_submit_or_read_a_guest_by_its_handle() {
    let (kernel, handle) = handled_in_session();
    let (stepped, _) = by_handle(&kernel, "ben", "STEP_BY_HANDLE", &handle);
    assert!(stepped["got"]["failure"].as_str().is_some_and(|e| e.contains("belongs to the session that opened it")), "{stepped}");
    let (listed, failures) = by_handle(&kernel, "ben", "TABLE_BY_HANDLE", &handle);
    assert!(failures.contains("belongs to the session that opened it"), "{listed} {failures}");
    let (held, _) = by_handle(&kernel, "ben", "HOLD_BY_HANDLE", &handle);
    assert_eq!(held["got"]["answers"][0]["failure"]["kind"], json!("denied"), "{held}");
}

#[test]
fn control_q5_the_opener_steps_submits_and_reads_its_guest() {
    let (kernel, handle) = handled_in_session();
    let (stepped, _) = by_handle(&kernel, "ana", "STEP_BY_HANDLE", &handle);
    assert!(stepped["got"]["failure"].is_null(), "{stepped}");
    let (listed, failures) = by_handle(&kernel, "ana", "TABLE_BY_HANDLE", &handle);
    assert!(listed["got"].is_array(), "{listed} {failures}");
    let (held, _) = by_handle(&kernel, "ana", "HOLD_BY_HANDLE", &handle);
    assert!(held["got"]["failed"].is_null(), "{held}");
}

// EXEC-CONC-14: `program/navigate` on a guest opened with `program: true` (its host posts as one that calls back into its
// opener) is begun from the opener's running turn. The opener's turn parks on the guest's work as `program/open`'s does,
// so the mount is answered, never refused as a self-wait; with a viewer's locale or none.
mod navigate_into_a_calling_back_guest {
    use super::*;
    use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};
    use orbital_core_runtime::kernel::viewer_dispatch::{PostTo, RouteMount};

    struct CallingBackHost {
        kernel: Arc<RuntimeKernel>,
        locale: Option<&'static str>,
    }

    impl GuestHost for CallingBackHost {
        fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg")))
        }
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
            self.kernel.register_schema(schema).map_err(|e| e.to_string())
        }
        fn mount_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
            let orbital_core_runtime::kernel::guest_hosting::GuestMount { route, crumb, seeds, payload, viewer, op } = ask;
            let turn = self.kernel.program_turn();
            let _op = op.map(|op| turn.enter_op(op));
            let mount = RouteMount { owed: Default::default(), route: route.map(str::to_string), crumb: crumb.map(str::to_string), seeds: seeds.to_vec(), entity_id: None, payload, locale: self.locale.map(str::to_string), viewer: viewer.cloned() };
            self.kernel
                .post_route_mount(&turn, mount, None, None, PostTo::Guest { calls_back: true })
                .when_ready(move |landed| done(landed.map_err(|e| e.to_string())));
            // This host's kernel runs on the calling thread, so nothing runs the posted mount unless the host does.
            self.kernel.settle_host_work();
        }
        fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn tick_pass(&self) -> Result<orbital_core_runtime::resumable::DispatchOutcomes, String> {
            Ok(Default::default())
        }
        fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host delivers no inbound hook")))
        }
        fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
            done(Err("this guest's host opens no .lolo leg".to_string()))
        }
        fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
            (ask.done)(Err("this guest's host runs no single step".to_string()))
        }
    }

    struct Hosting(Arc<CallingBackHost>);

    impl GuestHosting for Hosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    fn navigated(locale: Option<&'static str>) -> serde_json::Value {
        let (kernel, _sink, _handles) = served(opener_schema(shop_opener_transitions(), serde_json::Value::Null, serde_json::Value::Null));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(Hosting(Arc::new(CallingBackHost { kernel: guest_kernel, locale }))));
        let opened = owner_event(&kernel, "GO", json!({ "program": shop(), "options": { "split": true, "integrations": "live" } }));
        assert!(opened["guest"].as_str().is_some_and(|g| g.starts_with("guest-")), "the hosted guest opens: {opened}");
        owner_event(&kernel, "NAV", json!({ "route": "/list", "rows": [] }))
    }

    /// A kernel whose host answers its owners' asks (a completion sink and a native host) and runs its owners, so a turn
    /// parked on guest work is answered on another thread, as a served program's is.
    fn served(program: OrbitalSchema) -> (Arc<RuntimeKernel>, Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
        use orbital_core_runtime::entity_source::EntitySource;
        use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
        use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes};
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
        kernel.register_schema(program).unwrap();
        let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
        let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let answer: Arc<dyn CompletionAnswerer> = native;
        let sink = Arc::new(KernelCompletionSink::new(
            kernel.clone(),
            answer,
            Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        let _ = kernel.start_owners();
        (kernel, sink, handles)
    }

    /// `event` run as a message of the opener's program mailbox, as a served host's request runs it.
    fn owner_event(kernel: &Arc<RuntimeKernel>, event: &'static str, payload: serde_json::Value) -> serde_json::Value {
        use orbital_core_runtime::kernel::viewer_dispatch::{event_start, ViewerDispatch};
        let payload: Value = from_json_value(&payload).unwrap();
        let start = event_start("Opener".to_string(), None, event.to_string(), payload, None, None, None);
        let reply = kernel.program_turn().send_program_dispatch(ViewerDispatch::new(None, None, start)).unwrap_or_else(|_| panic!("the opener's dispatch was not sent to its mailbox"));
        reply.wait().expect("the opener's turn ended");
        entity(kernel)
    }

    #[test]
    fn program_navigate_from_the_openers_turn_mounts_the_route_of_a_calling_back_guest() {
        let after = navigated(None);
        let refused = after["refused"]["error"].as_str().unwrap_or_default();
        assert!(!refused.contains("EXEC-CONC-14"), "the mount was refused as a self-wait: {after}");
        assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
        assert!(after["got"]["rendered"].as_array().is_some_and(|r| !r.is_empty()), "the navigate's answer carries what its parked mount painted: {after}");
    }

    #[test]
    fn program_navigate_with_a_locale_mounts_the_route_of_a_calling_back_guest() {
        let after = navigated(Some("en"));
        assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
        assert!(after["got"]["rendered"].as_array().is_some_and(|r| !r.is_empty()), "the navigate's answer carries what its parked mount painted: {after}");
    }
}

/// The std P-044 mount fixture: Seer (boot and `/other`) hears `$MOUNT` and emits NOTED; Shelf (`/home`) listens to NOTED only after its INIT.
fn mount_postponing_guest() -> serde_json::Value {
    let seer_effects = json!([["set", "@entity.page", "@payload.page"], ["emit", "NOTED", { "page": "@payload.page" }]]);
    json!({
        "name": "mount",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "page", "type": "string", "default": "" },
                { "name": "seen", "type": "number", "default": 0 }
            ] },
            "traits": [
                {
                    "name": "Seer",
                    "linkedEntity": "Cell",
                    "emits": [{ "event": "NOTED", "scope": "internal", "payloadSchema": [{ "name": "page", "type": "string", "required": true }] }],
                    "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
                    "stateMachine": {
                        "states": [{ "name": "fresh", "isInitial": true }, { "name": "ready" }],
                        "events": [
                            { "key": "INIT", "name": "Initialize" },
                            { "key": "SEEN", "name": "Seen", "payloadSchema": [{ "name": "page", "type": "string", "required": true }] }
                        ],
                        "transitions": [
                            { "from": "fresh", "to": "ready", "event": "INIT" },
                            { "from": "ready", "to": "ready", "event": "INIT" },
                            { "from": "fresh", "to": "fresh", "event": "SEEN", "effects": seer_effects },
                            { "from": "ready", "to": "ready", "event": "SEEN", "effects": seer_effects }
                        ]
                    }
                },
                {
                    "name": "Shelf",
                    "linkedEntity": "Cell",
                    "listens": [{ "event": "NOTED", "triggers": "NOTED", "source": { "kind": "trait", "trait": "Seer" } }],
                    "stateMachine": {
                        "states": [{ "name": "fresh", "isInitial": true }, { "name": "ready" }],
                        "events": [
                            { "key": "INIT", "name": "Initialize" },
                            { "key": "NOTED", "name": "Noted", "payloadSchema": [{ "name": "page", "type": "string", "required": true }] },
                            { "key": "REPORT", "name": "Report" }
                        ],
                        "transitions": [
                            { "from": "fresh", "to": "ready", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "shelf" }]] },
                            { "from": "ready", "to": "ready", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography", "content": "shelf" }]] },
                            { "from": "ready", "to": "ready", "event": "NOTED", "effects": [["set", "@entity.seen", ["+", "@entity.seen", 1]]] },
                            { "from": "ready", "to": "ready", "event": "REPORT", "effects": [["render-ui", "main", { "type": "typography", "content": ["str/concat", "seen:", "@entity.seen"] }]] }
                        ]
                    }
                }
            ],
            "pages": [
                { "name": "Start", "path": "", "protocol": "boot", "traits": [{ "ref": "Seer" }] },
                { "name": "Home", "path": "/home", "traits": [{ "ref": "Shelf" }] },
                { "name": "Other", "path": "/other", "isInitial": true, "traits": [{ "ref": "Seer" }] }
            ]
        }]
    })
}

// G-CROSS-1268: EXEC-SEED-2 / EXEC-QUEUE-14 / EXEC-CONC-9a: the open answers, Shelf INITs, and the postponed NOTED is re-offered after that state change.
#[test]
fn a_step_that_opens_a_route_whose_mount_postpones_a_delivery_answers_and_inits_the_page() {
    let (_, after) = open_shop(mount_postponing_guest(), json!({ "route": "/home" }));
    let refused = after["refused"].to_string();
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "the open must answer: {after}");
    assert!(!refused.contains("never be answered"), "no SelfWait: {after}");
    assert_eq!(after["got"]["states"]["Shelf"], "ready", "Shelf's INIT ran and the re-offered NOTED found it ready: {after}");
    assert!(painted(&after["got"]).contains(&"shelf".to_string()), "Shelf's INIT painted: {after}");
}

// G-CROSS-1268: EXEC-QUEUE-14: Shelf never leaves `fresh`, so the postponed NOTED is never re-offered to a ready Shelf; the open still answers.
#[test]
fn a_route_open_whose_postponed_delivery_never_finds_an_init_still_answers() {
    let mut guest = serde_json::to_value(mount_postponing_guest()).expect("the guest serializes");
    let mut removed = 0;
    let mut strip = |value: &mut serde_json::Value| {
        if let Some(transitions) = value.as_array_mut() {
            let before = transitions.len();
            transitions.retain(|t| !(t["from"] == "fresh" && t["event"] == "INIT" && t["effects"].to_string().contains("shelf")));
            removed += before - transitions.len();
        }
    };
    fn walk(value: &mut serde_json::Value, strip: &mut dyn FnMut(&mut serde_json::Value)) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(transitions) = map.get_mut("transitions") {
                    strip(transitions);
                }
                map.values_mut().for_each(|child| walk(child, strip));
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|child| walk(child, strip)),
            _ => {}
        }
    }
    walk(&mut guest, &mut strip);
    assert_eq!(removed, 1, "Shelf's INIT transition was removed");
    let (_, after) = open_shop(guest, json!({ "route": "/home" }));
    let refused = after["refused"].to_string();
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null) && !refused.contains("refused"), "the open must answer: {after}");
    let fired_noted = after["got"]["outcomes"].as_array().into_iter().flatten().any(|o| o["trait"] == "Shelf" && o["event"] == "NOTED" && o["fired"] == true);
    assert!(!fired_noted, "no Shelf.NOTED fired without an INIT: {after}");
}

// G-CROSS-1268: EXEC-SEED-2 / EXEC-QUEUE-14 / EXEC-CONC-9a: control, the same /home mount with no delivery to postpone answers.
#[test]
fn control_a_route_open_with_no_postponed_delivery_answers() {
    let mut guest = mount_postponing_guest();
    // Seer's mount answer emits nothing, so no delivery waits for Shelf.
    let quiet = serde_json::to_string(&guest).unwrap_or_default().replace(r#",["emit","NOTED",{"page":"@payload.page"}]"#, "");
    guest = from_json_str(&quiet).unwrap_or(guest);
    assert!(!quiet.contains(r#"["emit","NOTED""#), "the control's Seer emits nothing");
    let (_, after) = open_shop(guest, json!({ "route": "/home" }));
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert_eq!(after["got"]["states"]["Shelf"], "ready", "Shelf mounted and ran INIT: {after}");
}

// G-CROSS-1268 follow-on, EXEC-QUEUE-14: the delivery postponed during the mount is re-offered after Shelf's INIT, so Shelf's row moves.
#[test]
fn a_postponed_mount_delivery_is_replayed_after_the_page_inits_so_its_row_moves() {
    let (kernel, after) = open_shop(mount_postponing_guest(), json!({ "route": "/home" }));
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "the open must answer: {after}");
    // EXEC-INBOUND-1: the replay is open work of the mount that sent it, so the open's own answer carries it, after Shelf's INIT.
    let moved: Vec<String> = after["got"]["outcomes"].as_array().into_iter().flatten().map(|o| format!("{}.{}", o["trait"].as_str().unwrap_or(""), o["event"].as_str().unwrap_or(""))).collect();
    let init = moved.iter().position(|m| m == "Shelf.INIT");
    let noted = moved.iter().rposition(|m| m == "Shelf.NOTED");
    assert!(matches!((init, noted), (Some(i), Some(n)) if n > i), "Shelf's NOTED is replayed in the open, after its INIT: {moved:?}");
    let read = shop_event(&kernel, "STEP", json!({ "address": "Shelf.REPORT" }));
    assert!(painted(&read["got"]).contains(&"seen:1".to_string()), "the replayed NOTED incremented Shelf's seen: {read}");
}

// G-CROSS-1268 follow-on, EXEC-QUEUE-14: control, with nothing postponed Shelf's row stays at zero.
#[test]
fn control_a_route_open_with_no_postponed_delivery_leaves_the_row_unmoved() {
    let quiet = serde_json::to_string(&mount_postponing_guest()).unwrap_or_default().replace(r#",["emit","NOTED",{"page":"@payload.page"}]"#, "");
    let guest: serde_json::Value = from_json_str(&quiet).expect("the quiet guest parses");
    let (kernel, _) = open_shop(guest, json!({ "route": "/home" }));
    let read = shop_event(&kernel, "STEP", json!({ "address": "Shelf.REPORT" }));
    assert!(painted(&read["got"]).contains(&"seen:0".to_string()), "no delivery, no increment: {read}");
}

/// A guest that reads the file each of its two events names.
fn granted_reader(granted: &str, other: &str) -> serde_json::Value {
    let read = |from: &str, event: &str, path: &str, success: &str, failure: &str| {
        json!({ "from": from, "to": from, "event": event, "effects": [["os/read-file", path, { "emit": { "success": success, "failure": failure } }]] })
    };
    json!({
        "name": "Granted", "typeContractVersion": 1,
        "orbitals": [{
            "name": "G",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Reader", "linkedEntity": "Cell",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "read" }, { "name": "refused" }, { "name": "leaked" }],
                    "transitions": [
                        read("idle", "READ_GRANTED", granted, "GRANTED_READ", "GRANTED_REFUSED"),
                        read("read", "READ_OTHER", other, "OTHER_READ", "OTHER_REFUSED"),
                        { "from": "idle", "to": "read", "event": "GRANTED_READ" },
                        { "from": "read", "to": "refused", "event": "OTHER_REFUSED" },
                        { "from": "read", "to": "leaked", "event": "OTHER_READ" }
                    ] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Reader" }] }]
        }]
    })
}

// EXEC-CONC-7: a guest runs with only the grants it is passed, whoever's scheduler runs it.
#[test]
fn control_a_guest_opened_with_grants_is_answered_by_those_grants() {
    let dir = std::env::temp_dir().join(format!("orb-guest-grants-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    let granted = dir.join("granted.txt").to_string_lossy().into_owned();
    let other = dir.join("other.txt").to_string_lossy().into_owned();
    std::fs::write(&granted, "g").unwrap();
    std::fs::write(&other, "o").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let (guest_grant, held) = (granted.clone(), format!("{}/**", dir.to_string_lossy()));
    let program = granted_reader(&granted, &other);
    std::thread::spawn(move || {
        let tell = |event: &str| json!(["program/dispatch", event, {}, { "guest": "@entity.guest", "emit": emit() }]);
        let schema = opener_schema(
            json!([
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "grants": { "fs": [{ "glob": guest_grant, "modes": ["read"] }] }, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                ] },
                { "from": "idle", "to": "idle", "event": "GRANTED", "effects": [tell("Reader.READ_GRANTED")] },
                { "from": "idle", "to": "idle", "event": "OTHER", "effects": [tell("Reader.READ_OTHER")] }
            ]),
            json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "fs": [{ "glob": held, "modes": ["read"] }] }),
            serde_json::Value::Null,
        );
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn orbital_core_runtime::entity_source::EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), KernelConfig::new(crate::support::THREADS));
        kernel.register_schema(schema).unwrap();
        let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
        let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let sink = Arc::new(orbital_core_runtime::os_host::completion::KernelCompletionSink::new(
            kernel.clone(),
            native,
            Arc::new(|_: &orbital_core_runtime::resumable::CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {}),
        ));
        handles.completions.set_sink(sink.clone());
        let _ = kernel.start_owners();
        let program: Value = from_json_value(&json!({ "program": program })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        let opened = entity(&kernel);
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GRANTED", Value::Null).unwrap();
        let first = entity(&kernel);
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "OTHER", Value::Null).unwrap();
        let _ = tx.send((opened, first, entity(&kernel)));
    });
    let answered = rx.recv_timeout(std::time::Duration::from_secs(30));
    let _ = std::fs::remove_dir_all(&dir);
    let (opened, first, second) = answered.expect("the granted guest's dispatches ended");
    assert!(opened["guest"].is_string(), "the guest opened: {opened}");
    assert_eq!(first["got"]["states"]["Reader"], "read", "the granted read did not answer: {first}");
    assert_eq!(second["got"]["states"]["Reader"], "refused", "the ungranted read was not refused: {second}");
}

// A credential the guest's host cannot read fails `program/inputs`; only `Ok(None)` reads as absent.
mod guest_credential_read {
    use super::*;
    use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};

    struct CredentialHost {
        kernel: Arc<RuntimeKernel>,
        read: Result<Option<String>, String>,
    }

    impl GuestHost for CredentialHost {
        fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg")))
        }
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            self.read.clone()
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
            self.kernel.register_schema(schema).map_err(|e| e.to_string())
        }
        fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn tick_pass(&self) -> Result<orbital_core_runtime::resumable::DispatchOutcomes, String> {
            Ok(Default::default())
        }
        fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
            done(Err(orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host delivers no inbound hook")))
        }
        fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
            done(Err("this guest's host opens no .lolo leg".to_string()))
        }
        fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
            (ask.done)(Err("this guest's host runs no single step".to_string()))
        }
    }

    struct CredentialHosting(Arc<CredentialHost>);

    impl GuestHosting for CredentialHosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    fn credential_guest() -> serde_json::Value {
        json!({
            "name": "Secret",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Secrets",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Shown", "linkedEntity": "Doc", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "A", "effects": [["credential-status", { "credential": "STRIPE", "scope": "app" }, { "emit": { "success": "READ_DONE", "failure": "READ_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "READ_DONE" },
                        { "from": "idle", "to": "idle", "event": "READ_FAILED" }
                    ] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Shown" }] }]
            }]
        })
    }

    fn inspected(read: Result<Option<String>, String>) -> serde_json::Value {
        let kernel = opener_granted(json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [
                ["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
            ] },
            { "from": "idle", "to": "idle", "event": "INSPECT", "effects": [
                ["program/inputs", { "guest": "@entity.guest", "credentials": true }, { "emit": emit() }]
            ] }
        ]), json!({ "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }] }));
        let guest_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        kernel.set_guest_hosting(Arc::new(CredentialHosting(Arc::new(CredentialHost { kernel: guest_kernel, read }))));
        let program: Value = from_json_value(&json!({ "program": credential_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).unwrap();
        assert!(entity(&kernel)["guest"].is_string(), "the guest opened: {}", entity(&kernel));
        run(&kernel, "INSPECT")
    }

    #[test]
    fn a_credential_the_host_fails_to_read_fails_the_inputs_read_not_reads_as_absent() {
        let after = inspected(Err("the vault is locked".to_string()));
        let refused = after["refused"]["error"].as_str().unwrap_or_default();
        assert!(refused.contains("program/inputs: reading the credential STRIPE: the vault is locked"), "{after}");
        assert!(after["got"].get("credentials").is_none_or(serde_json::Value::is_null), "{after}");
    }

    #[test]
    fn control_a_credential_the_host_does_not_hold_reads_as_absent() {
        let after = inspected(Ok(None));
        assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
        assert_eq!(after["got"]["credentials"], json!([{ "name": "STRIPE", "set": false, "tail": "" }]), "{after}");
    }
}
