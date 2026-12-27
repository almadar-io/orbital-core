// EXEC-STEP-1a/1b: a listen edge with a `key` clause (`per <expr>` in .lolo) steps the row of the listener's entity
// whose id the expression names. The row is created from defaults on first use with INIT once, a key that is not a
// non-empty string is refused as DELIVERY_REJECTED, and a row that is quiet is dropped.

use crate::support::door::run;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::effect_types::Effect;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn listen(event: &str, triggers: &str, from: &str, key: Option<Json>) -> Json {
    let mut edge = json!({ "event": event, "triggers": triggers, "source": { "kind": "orbital", "orbital": "CallerOrbital", "trait": from } });
    if let Some(key) = key {
        edge["key"] = key;
    }
    edge
}

fn schema(key: Option<Json>, with_init: bool) -> Json {
    let init = if with_init {
        json!([{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "INITED", { "key": "@entity.id" }]] }])
    } else {
        json!([])
    };
    let mut slot_arms = vec![
        json!({ "from": "idle", "to": "busy", "event": "SEND", "effects": [
            ["set", "@entity.val", "@payload.n"],
            ["emit", "SENT", { "key": "@entity.id", "val": "@entity.val" }],
            ["emit", "AGAIN", {}]
        ] }),
        json!({ "from": "busy", "to": "busy", "event": "AGAIN", "effects": [["emit", "AGAINED", { "key": "@entity.id" }]] }),
        json!({ "from": "idle", "to": "idle", "event": "REPLY", "effects": [["emit", "STRAY", { "key": "@entity.id" }]] }),
        json!({ "from": "busy", "to": "busy", "event": "SEND", "effects": [
            ["emit", "REFUSED", { "key": "@entity.id", "val": "@entity.val" }]
        ] }),
        json!({ "from": "busy", "to": "idle", "event": "REPLY", "effects": [
            ["emit", "REPLIED", { "key": "@entity.id", "val": "@entity.val" }],
            ["set", "@entity.val", 0]
        ] }),
    ];
    slot_arms.extend(init.as_array().cloned().unwrap_or_default());
    json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [
            {
                "name": "CallerOrbital",
                "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Caller", "linkedEntity": "Call",
                    "listens": [listen("DELIVERY_REJECTED", "REJECTED", "Caller", None)],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SEND", { "key": "@payload.key", "n": "@payload.n" }]] },
                            { "from": "idle", "to": "idle", "event": "BACK", "effects": [["emit", "REPLY", { "key": "@payload.key" }]] },
                            { "from": "idle", "to": "idle", "event": "REJECTED", "effects": [["emit", "WAS_REJECTED", { "reason": "@payload.reason" }]] }
                        ] }
                }]
            },
            {
                "name": "SlotOrbital",
                "entity": { "name": "Slot", "persistence": "runtime",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "val", "type": "number", "default": 0 }] },
                "traits": [{
                    "name": "PerKey", "linkedEntity": "Slot",
                    "listens": [
                        listen("SEND", "SEND", "Caller", key.clone()),
                        listen("REPLY", "REPLY", "Caller", key)
                    ],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }], "transitions": slot_arms }
                }]
            }
        ]
    })
}

fn kernel(key: Option<Json>, with_init: bool) -> (std::sync::Arc<RuntimeKernel>, Arc<InMemoryEntityCache>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = crate::support::TestKernel::server()
        .source(cache.clone() as Arc<dyn EntitySource>)
        .build(schema(key, with_init));
    (k, cache)
}

fn per_payload_key() -> Option<Json> {
    Some(json!("@payload.key"))
}

fn val(j: Json) -> Value {
    from_json_value(&j).unwrap()
}

fn whole(v: Json) -> Json {
    match v {
        Json::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 => json!(f as i64),
            _ => Json::Number(n),
        },
        Json::Object(m) => Json::Object(m.into_iter().map(|(k, v)| (k, whole(v))).collect()),
        other => other,
    }
}

fn emits(
    outcomes: &[(
        String,
        orbital_core_runtime::process_result::ProcessEventResult,
    )],
) -> Vec<(String, Json)> {
    outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| match &er.effect {
            Effect::Emit { event, payload } => {
                Some((event.clone(), whole(serde_json::to_value(payload).unwrap())))
            }
            _ => None,
        })
        .collect()
}

fn go(k: &RuntimeKernel, key: Json, n: i64) -> Vec<(String, Json)> {
    emits(
        &run(&k.program_turn(), "Caller", None, "GO", val(json!({ "key": key, "n": n })))
            .unwrap(),
    )
}

fn back(k: &RuntimeKernel, key: Json) -> Vec<(String, Json)> {
    emits(
        &run(&k.program_turn(), "Caller", None, "BACK", val(json!({ "key": key })))
            .unwrap(),
    )
}

// EXEC-TICK-5: a keyed trait's tick is due by the state of its live rows, never by the singleton it does not tick on.
#[test]
fn a_keyed_traits_tick_names_a_wake_only_while_a_row_is_in_its_state() {
    let mut program = schema(per_payload_key(), false);
    program["orbitals"][1]["traits"][0]["ticks"] =
        json!([{ "name": "beat", "interval": "frame", "runsInBackground": true, "appliesTo": ["busy"], "effects": [["log", "tick"]] }]);
    let k = crate::support::TestKernel::server().build(program);
    assert_eq!(k.next_wake_in_ms(0), None, "no row is live");
    go(&k, json!("a"), 1);
    assert_eq!(k.next_wake_in_ms(1), Some(0), "row a is busy");
    back(&k, json!("a"));
    assert_eq!(k.next_wake_in_ms(2), None, "row a is idle again");
}

fn state(k: &RuntimeKernel, row: Option<&str>) -> Option<String> {
    k.program_turn().get_state("PerKey", row).map(|s| s.current_state)
}

fn rows(cache: &InMemoryEntityCache) -> Vec<String> {
    let mut ids: Vec<String> = cache
        .list("Slot")
        .unwrap()
        .iter()
        .filter_map(|r| {
            r.get_path("id").as_deref()
                .and_then(|v| v.as_str().map(str::to_string))
        })
        .collect();
    ids.sort();
    ids
}

fn named(emitted: &[(String, Json)], event: &str) -> Vec<Json> {
    emitted
        .iter()
        .filter(|(e, _)| e == event)
        .map(|(_, p)| p.clone())
        .collect()
}

#[test]
fn two_keys_step_independently_each_on_its_own_row() {
    let (k, _) = kernel(per_payload_key(), false);
    let a = go(&k, json!("A"), 1);
    let b = go(&k, json!("B"), 2);
    assert_eq!(named(&a, "SENT"), [json!({ "key": "A", "val": 1 })]);
    assert_eq!(named(&b, "SENT"), [json!({ "key": "B", "val": 2 })]);
    assert!(
        named(&b, "REFUSED").is_empty(),
        "B must not see A's busy state: {b:?}"
    );
    assert_eq!(state(&k, Some("A")).as_deref(), Some("busy"));
    assert_eq!(state(&k, Some("B")).as_deref(), Some("busy"));
    assert_eq!(
        state(&k, None),
        None,
        "no delivery reached the singleton frame"
    );
    let replied = back(&k, json!("A"));
    assert_eq!(
        named(&replied, "REPLIED"),
        [json!({ "key": "A", "val": 1 })]
    );
    assert_eq!(
        state(&k, Some("B")).as_deref(),
        Some("busy"),
        "A's reply never touched B"
    );
}

#[test]
fn control_without_a_key_clause_both_deliveries_share_the_singleton_frame() {
    let (k, _) = kernel(None, false);
    go(&k, json!("A"), 1);
    let b = go(&k, json!("B"), 2);
    assert_eq!(named(&b, "REFUSED").len(), 1, "{b:?}");
    assert_eq!(state(&k, None).as_deref(), Some("busy"));
    assert_eq!(state(&k, Some("A")), None);
}

fn kernel_with_send_source(source: Option<Json>) -> std::sync::Arc<RuntimeKernel> {
    let mut program = schema(per_payload_key(), false);
    let edge = program["orbitals"][1]["traits"][0]["listens"][0].as_object_mut().unwrap();
    match source {
        Some(source) => edge.insert("source".to_string(), source),
        None => edge.remove("source"),
    };
    crate::support::TestKernel::server()
        .source(Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>)
        .build(program)
}

#[test]
fn c72_a_listen_naming_no_source_hears_nothing() {
    let k = kernel_with_send_source(None);
    let emitted = go(&k, json!("A"), 1);
    assert!(named(&emitted, "SENT").is_empty(), "{emitted:?}");
    assert_eq!(state(&k, Some("A")), None);
}

#[test]
fn control_c72_a_wildcard_listen_hears_any_trait() {
    let k = kernel_with_send_source(Some(json!({ "kind": "any" })));
    let emitted = go(&k, json!("A"), 1);
    assert_eq!(named(&emitted, "SENT"), [json!({ "key": "A", "val": 1 })]);
}

#[test]
fn the_same_key_is_fifo_on_one_row() {
    let (k, _) = kernel(per_payload_key(), false);
    go(&k, json!("A"), 1);
    let second = go(&k, json!("A"), 2);
    assert_eq!(named(&second, "REFUSED"), [json!({ "key": "A", "val": 1 })]);
    let reply = back(&k, json!("A"));
    assert_eq!(named(&reply, "REPLIED"), [json!({ "key": "A", "val": 1 })]);
}

#[test]
fn first_use_creates_the_row_and_runs_init_once() {
    let (k, cache) = kernel(per_payload_key(), true);
    assert!(rows(&cache).is_empty());
    let first = go(&k, json!("A"), 1);
    assert_eq!(named(&first, "INITED"), [json!({ "key": "A" })]);
    assert_eq!(rows(&cache), ["A"]);
    let again = go(&k, json!("A"), 2);
    assert!(
        named(&again, "INITED").is_empty(),
        "INIT runs once per row: {again:?}"
    );
    let other = go(&k, json!("B"), 3);
    assert_eq!(named(&other, "INITED"), [json!({ "key": "B" })]);
    assert_eq!(rows(&cache), ["A", "B"]);
}

#[test]
fn a_key_that_is_not_a_non_empty_string_is_refused_never_the_singleton() {
    for bad in [json!(""), json!(7), Json::Null] {
        let (k, cache) = kernel(per_payload_key(), false);
        let emitted = go(&k, bad.clone(), 1);
        assert_eq!(
            named(&emitted, "WAS_REJECTED"),
            [json!({ "reason": "key-invalid" })],
            "key {bad}: {emitted:?}"
        );
        assert_eq!(
            state(&k, None),
            None,
            "key {bad} must not reach the singleton"
        );
        assert!(rows(&cache).is_empty(), "key {bad} must not create a row");
    }
}

fn host_start(k: &RuntimeKernel, row: &str, event: &str, payload: Json) -> Vec<(String, Json)> {
    emits(&run(&k.program_turn(), "PerKey", Some(row), event, val(payload)).unwrap())
}

// G-ORBITAL-CORE-292: a host's entry addressed to a keyed row that is not made yet makes it as a delivery does: its id is
// the key, its INIT steps first, and the entry's step reads the key as `@entity.id`.
#[test]
fn a_host_entry_to_an_unmade_keyed_row_makes_it_and_reads_its_key_as_the_entity_id() {
    let (k, cache) = kernel(per_payload_key(), true);
    let emitted = host_start(&k, "A", "SEND", json!({ "n": 4 }));
    assert_eq!(named(&emitted, "INITED"), [json!({ "key": "A" })], "{emitted:?}");
    assert_eq!(named(&emitted, "SENT"), [json!({ "key": "A", "val": 4 })], "{emitted:?}");
    assert_eq!(rows(&cache), ["A"]);
    assert_eq!(state(&k, Some("A")).as_deref(), Some("busy"));
}

// Control: an entry to a row that is already made steps it with its id and runs no INIT.
#[test]
fn control_a_host_entry_to_a_made_row_keeps_its_id_and_runs_no_init() {
    let (k, cache) = kernel(per_payload_key(), true);
    go(&k, json!("A"), 1);
    let emitted = host_start(&k, "A", "REPLY", json!({}));
    assert!(named(&emitted, "INITED").is_empty(), "{emitted:?}");
    assert_eq!(named(&emitted, "REPLIED"), [json!({ "key": "A", "val": 1 })], "{emitted:?}");
    assert!(rows(&cache).is_empty(), "idle with default fields: the row is dropped");
}

// EXEC-STEP-1a: the host door and the delivery door agree. A row is made with a new instance; an instance already
// held whose row was deleted is not made again by either.
#[test]
fn a_held_instance_whose_row_was_deleted_is_not_remade_by_a_host_entry_or_a_delivery() {
    let (k, cache) = kernel(per_payload_key(), true);
    go(&k, json!("A"), 1);
    cache.delete("Slot", "A").unwrap();
    let entry = host_start(&k, "A", "AGAIN", json!({}));
    assert!(named(&entry, "INITED").is_empty(), "{entry:?}");
    assert_eq!(named(&entry, "AGAINED").len(), 1, "{entry:?}");
    assert_eq!(rows(&cache), Vec::<String>::new(), "a host entry makes no row for a held instance");
    let delivered = go(&k, json!("A"), 2);
    assert!(named(&delivered, "INITED").is_empty(), "{delivered:?}");
    assert_eq!(named(&delivered, "REFUSED").len(), 1, "{delivered:?}");
    assert_eq!(rows(&cache), Vec::<String>::new(), "a delivery makes none either");
    assert_eq!(state(&k, Some("A")).as_deref(), Some("busy"));
}

// EXEC-STEP-1b: a quiet keyed row is dropped, a later delivery recreates it from defaults.
#[test]
fn a_quiet_row_is_dropped_and_a_later_delivery_recreates_it_from_defaults() {
    let (k, cache) = kernel(per_payload_key(), true);
    go(&k, json!("A"), 1);
    assert_eq!(rows(&cache), ["A"]);
    back(&k, json!("A"));
    assert_eq!(
        rows(&cache),
        Vec::<String>::new(),
        "idle with default fields: the row is dropped"
    );
    assert_eq!(state(&k, Some("A")), None);
    let fresh = go(&k, json!("A"), 5);
    assert_eq!(
        named(&fresh, "INITED"),
        [json!({ "key": "A" })],
        "a fresh row runs INIT again"
    );
    assert_eq!(named(&fresh, "SENT"), [json!({ "key": "A", "val": 5 })]);
}

/// The Slot program with a `bytes` field (declared default `""`, base64 text) that SEND fills and REPLY writes back.
fn kernel_with_bytes() -> (std::sync::Arc<RuntimeKernel>, Arc<InMemoryEntityCache>) {
    let mut program = schema(per_payload_key(), false);
    let slot = &mut program["orbitals"][1];
    slot["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "buf", "type": "bytes", "default": "" }));
    for arm in slot["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap() {
        let set = match (arm["from"].as_str(), arm["event"].as_str()) {
            (Some("idle"), Some("SEND")) => json!(["set", "@entity.buf", ["bytes/from-string", "held"]]),
            (Some("busy"), Some("REPLY")) => json!(["set", "@entity.buf", ["bytes/from-string", ""]]),
            _ => continue,
        };
        arm["effects"].as_array_mut().unwrap().push(set);
    }
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = crate::support::TestKernel::server().source(cache.clone() as Arc<dyn EntitySource>).build(program);
    (k, cache)
}

// G-CROSS-852: a `bytes` field's declared default is bytes, so a row that writes it back is quiet (std-http-client).
#[test]
fn a_row_that_writes_its_bytes_field_back_to_the_default_is_dropped() {
    let (k, cache) = kernel_with_bytes();
    go(&k, json!("A"), 1);
    assert_eq!(rows(&cache), ["A"]);
    back(&k, json!("A"));
    assert_eq!(rows(&cache), Vec::<String>::new(), "idle, val 0 and buf empty bytes: the row is dropped");
}

#[test]
fn control_a_row_still_holding_bytes_is_kept() {
    let (k, cache) = kernel_with_bytes();
    go(&k, json!("A"), 1);
    assert_eq!(rows(&cache), ["A"], "busy and holding bytes");
}

#[test]
fn control_a_busy_row_is_not_dropped() {
    let (k, cache) = kernel(per_payload_key(), false);
    go(&k, json!("A"), 1);
    go(&k, json!("B"), 2);
    back(&k, json!("A"));
    assert_eq!(rows(&cache), ["B"]);
}

#[test]
fn a_same_trait_cascade_stays_on_the_row_that_made_it() {
    let (k, _) = kernel(per_payload_key(), false);
    let a = go(&k, json!("A"), 1);
    assert_eq!(named(&a, "AGAINED"), [json!({ "key": "A" })], "{a:?}");
}

#[test]
fn control_a_same_trait_cascade_without_a_key_clause_runs_on_the_singleton() {
    let (k, _) = kernel(None, false);
    let a = go(&k, json!("A"), 1);
    assert_eq!(named(&a, "AGAINED").len(), 1, "{a:?}");
}

/// `Slot` stored, its `@create` admitting only the row keyed `ok`.
fn rows_after_keyed_on_guarded_slot(key: &str) -> Vec<String> {
    let mut program = schema(per_payload_key(), false);
    let slot = &mut program["orbitals"][1]["entity"];
    slot["persistence"] = json!("persistent");
    slot["read_policy"] = json!(true);
    slot["create_policy"] = json!(["=", "@entity.id", "ok"]);
    slot["update_policy"] = json!(true);
    slot["delete_policy"] = json!(true);
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = crate::support::TestKernel::server()
        .source(cache.clone() as Arc<dyn EntitySource>)
        .build(program);
    run(&k.program_turn(), "Caller", None, "GO", val(json!({ "key": key, "n": 1 }))).unwrap();
    rows(&cache)
}

/// What a `GO` to `key` emits when a second, unkeyed listener hears `SEND` after the keyed `Slot`, whose `@create`
/// admits only `ok`.
fn heard_beside_a_guarded_slot(key: &str) -> Vec<(String, Json)> {
    let mut program = schema(per_payload_key(), false);
    let slot = &mut program["orbitals"][1]["entity"];
    slot["persistence"] = json!("persistent");
    slot["read_policy"] = json!(true);
    slot["create_policy"] = json!(["=", "@entity.id", "ok"]);
    slot["update_policy"] = json!(true);
    slot["delete_policy"] = json!(true);
    program["orbitals"].as_array_mut().unwrap().push(json!({
        "name": "OtherOrbital",
        "entity": { "name": "Ear", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{
            "name": "Other", "linkedEntity": "Ear",
            "listens": [listen("SEND", "SEND", "Caller", None)],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SEND", "effects": [["emit", "HEARD", {}]] }] }
        }]
    }));
    let k = crate::support::TestKernel::server().build(program);
    emits(&run(&k.program_turn(), "Caller", None, "GO", val(json!({ "key": key, "n": 1 }))).unwrap())
}

#[test]
fn a_refused_keyed_row_does_not_fail_its_senders_other_deliveries() {
    let emitted = heard_beside_a_guarded_slot("no");
    assert_eq!(named(&emitted, "HEARD").len(), 1, "{emitted:?}");
    assert_eq!(named(&emitted, "WAS_REJECTED"), [json!({ "reason": "denied" })], "{emitted:?}");
    assert_eq!(named(&emitted, "SENT"), Vec::<Json>::new(), "{emitted:?}");
}

#[test]
fn control_an_admitted_keyed_row_is_delivered_beside_the_other_listener() {
    let emitted = heard_beside_a_guarded_slot("ok");
    assert_eq!(named(&emitted, "HEARD").len(), 1, "{emitted:?}");
    assert_eq!(named(&emitted, "SENT").len(), 1, "{emitted:?}");
    assert_eq!(named(&emitted, "WAS_REJECTED"), Vec::<Json>::new(), "{emitted:?}");
}

/// What a program `GO` emits when `PerKey`'s one arm names `arm_event` but carries `GO`'s event id, and its guard reads
/// `@user`.
fn fired_by_arm(arm_event: &str) -> Vec<(String, Json)> {
    let mut program = schema(None, false);
    program["orbitals"][1]["traits"][0]["listens"] = json!([]);
    // A host-posted `GO` is no step the program started (R3), so the trait states its step owner.
    program["orbitals"][1]["traits"][0]["config"] = json!({ "stepOwner": { "type": "string", "default": "program" } });
    program["orbitals"][1]["traits"][0]["stateMachine"] = json!({
        "states": [{ "name": "idle", "isInitial": true }],
        "events": [{ "key": "GO", "name": "Go", "id": "evt_go" }],
        "transitions": [{ "from": "idle", "to": "idle", "event": arm_event, "eventId": "evt_go",
            "guard": ["=", "@user.program", true], "effects": [["emit", "FIRED", {}]] }]
    });
    let k = crate::support::TestKernel::server().build(program);
    emits(&run(&k.program_turn(), "PerKey", None, "GO", Value::Null).unwrap())
}

#[test]
fn an_arm_matched_by_event_id_reads_the_viewer() {
    assert_eq!(named(&fired_by_arm("RENAMED"), "FIRED").len(), 1);
}

#[test]
fn control_an_arm_matched_by_name_reads_the_viewer() {
    assert_eq!(named(&fired_by_arm("GO"), "FIRED").len(), 1);
}

#[test]
fn c44_a_keyed_row_is_created_only_where_create_admits() {
    assert_eq!(rows_after_keyed_on_guarded_slot("no"), Vec::<String>::new());
    assert_eq!(rows_after_keyed_on_guarded_slot("ok"), ["ok"]);
}

/// A request addressed to the unmade row `key` of `Slot`, whose `@create` admits only `ok`.
fn host_entry_to_a_guarded_slot(key: &str) -> Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError> {
    let mut program = schema(per_payload_key(), false);
    let slot = &mut program["orbitals"][1]["entity"];
    slot["persistence"] = json!("persistent");
    slot["read_policy"] = json!(true);
    slot["create_policy"] = json!(["=", "@entity.id", "ok"]);
    slot["update_policy"] = json!(true);
    slot["delete_policy"] = json!(true);
    let k = crate::support::TestKernel::server().build(program);
    run(&k.program_turn(), "PerKey", Some(key), "SEND", val(json!({ "n": 1 })))
}

#[test]
fn a_direct_request_for_a_row_create_refuses_is_answered_as_denied() {
    use orbital_core_base::failure::{FailureKind, Refusal};
    let Err(orbital_core_runtime::resumable::DispatchError::Kernel(error)) = host_entry_to_a_guarded_slot("no") else {
        panic!("the refused create must end the request with a kernel error");
    };
    assert_eq!((error.refusal(), error.failure()), (Refusal::DENIED, FailureKind::Denied), "{error}");
}

#[test]
fn control_a_direct_request_for_a_row_create_admits_is_answered() {
    let emitted = emits(&host_entry_to_a_guarded_slot("ok").unwrap());
    assert_eq!(named(&emitted, "SENT").len(), 1, "{emitted:?}");
}

#[test]
fn a_runtime_keyed_row_with_no_create_rule_is_refused_for_a_visitor() {
    let (k, _) = kernel(per_payload_key(), false);
    crate::support::identity::enable(&k, &[]);
    let outcomes = run(&k.host_turn(Some("c1")), "Caller", None, "GO", val(json!({ "key": "A", "n": 1 }))).unwrap();
    let emitted = emits(&outcomes);
    assert_eq!(named(&emitted, "SENT"), Vec::<Json>::new(), "the visitor's row was created: {emitted:?}");
    assert_eq!(named(&emitted, "WAS_REJECTED"), [json!({ "reason": "denied" })], "{emitted:?}");
}

#[test]
fn control_a_runtime_keyed_row_is_created_where_create_admits_the_visitor() {
    let mut program = schema(per_payload_key(), false);
    program["orbitals"][1]["entity"]["access_waivers"] = json!({ "create_anyone": true });
    let k = crate::support::TestKernel::server().build(program);
    crate::support::identity::enable(&k, &[]);
    let outcomes = run(&k.host_turn(Some("c1")), "Caller", None, "GO", val(json!({ "key": "A", "n": 1 }))).unwrap();
    let emitted = emits(&outcomes);
    assert_eq!(named(&emitted, "SENT"), [json!({ "key": "A", "val": 1 })], "{emitted:?}");
}

#[test]
fn control_c44_a_runtime_keyed_row_is_created() {
    let (k, cache) = kernel(per_payload_key(), false);
    go(&k, json!("A"), 1);
    assert_eq!(rows(&cache), ["A"]);
}

#[test]
fn a_refused_key_with_no_declared_listener_for_the_rejection_fails_the_dispatch() {
    let mut program = schema(per_payload_key(), false);
    program["orbitals"][0]["traits"][0]["listens"] = json!([]);
    let k = crate::support::TestKernel::server().build(program);
    let refused = run(&k.program_turn(), "Caller", None, "GO", val(json!({ "key": "", "n": 1 })));
    let message = refused.unwrap_err().to_string();
    assert!(
        message.contains("key-invalid") && message.contains("DELIVERY_REJECTED"),
        "{message}"
    );
}

fn memory_program() -> Json {
    let mut program = schema(per_payload_key(), false);
    let seen = |extra: &str| json!({ "key": "@entity.id", "prior": ["array/len", "@prevEvents"], "left": ["array/len", "@prevStates"], "via": extra });
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({ "from": "idle", "to": "idle", "event": "TWO_KEYS", "effects": [
                ["emit", "SEND", { "key": "A", "n": 1 }],
                ["emit", "SEND", { "key": "B", "n": 2 }]
            ] }),
            json!({ "from": "idle", "to": "idle", "event": "ONE_KEY_TWICE", "effects": [
                ["emit", "SEND", { "key": "A", "n": 1 }],
                ["emit", "SEND", { "key": "A", "n": 2 }]
            ] }),
        ]);
    let arms = program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"]
        .as_array_mut()
        .unwrap();
    arms[0] = json!({ "from": "idle", "to": "busy", "event": "SEND", "effects": [
        ["set", "@entity.val", "@payload.n"],
        ["emit", "SENT", seen("sent")]
    ] });
    arms[3] = json!({ "from": "busy", "to": "busy", "event": "SEND", "effects": [
        ["emit", "REFUSED", seen("refused")]
    ] });
    program
}

fn memory_kernel() -> std::sync::Arc<RuntimeKernel> {
    crate::support::TestKernel::server().build(memory_program())
}

fn dispatch_caller(k: &RuntimeKernel, event: &str) -> Vec<(String, Json)> {
    emits(&run(&k.program_turn(), "Caller", None, event, val(json!({}))).unwrap())
}

#[test]
fn prev_events_and_prev_states_are_per_row_not_per_trait() {
    let k = memory_kernel();
    let emitted = dispatch_caller(&k, "TWO_KEYS");
    let sent = named(&emitted, "SENT");
    assert_eq!(sent.len(), 2, "{emitted:?}");
    for payload in &sent {
        assert_eq!(
            payload["prior"],
            json!(1),
            "a row's log holds only its own deliveries, the current one included: {payload}"
        );
        assert_eq!(payload["left"], json!(0), "{payload}");
    }
}

#[test]
fn control_the_same_row_keeps_its_own_delivery_and_state_memory() {
    let k = memory_kernel();
    let emitted = dispatch_caller(&k, "ONE_KEY_TWICE");
    assert_eq!(named(&emitted, "SENT")[0]["prior"], json!(1), "{emitted:?}");
    let refused = named(&emitted, "REFUSED");
    assert_eq!(refused.len(), 1, "{emitted:?}");
    assert_eq!(
        refused[0]["prior"],
        json!(2),
        "the row saw its own first delivery: {emitted:?}"
    );
    assert_eq!(
        refused[0]["left"],
        json!(1),
        "it left idle once: {emitted:?}"
    );
}

mod keyed_completion {
    use super::*;
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};

    const TAB: &str = "tab-a";

    fn mounted(program: Json) -> EmbeddedServer {
        let server = EmbeddedServer::new(support_schema(program)).unwrap();
        crate::support::mount_session(&server, "CallerOrbital", TAB);
        server
    }

    fn program() -> Json {
        let mut program = schema(per_payload_key(), false);
        let call = json!(["call-service", "svc", "work", {}, { "key": "@payload.key", "emit": { "success": "DONE", "failure": "FAILED" } }]);
        let slot = &mut program["orbitals"][1]["traits"][0]["stateMachine"];
        slot["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "busy" }, { "name": "waiting" }]);
        slot["transitions"] = json!([
            { "from": "idle", "to": "waiting", "event": "SEND", "effects": [call] },
            { "from": "waiting", "to": "idle", "event": "DONE", "effects": [["emit", "DONE_SEEN", { "key": "@entity.id" }]] },
            { "from": "waiting", "to": "waiting", "event": "SEND", "effects": [["emit", "REFUSED", { "key": "@entity.id" }]] }
        ]);
        program
    }

    fn run(program: Json, event_payload: Json) -> (Vec<String>, Vec<String>) {
        let server = EmbeddedServer::new(support_schema(program)).unwrap();
        let request = orbital_core_runtime::effects::response::EventRequest {
            event: "GO".to_string(),
            target_trait: Some("Caller".to_string()),
            payload: Some(val(event_payload)),
            ..Default::default()
        };
        let mut sites = Vec::new();
        let mut progress = server.start("CallerOrbital", request).unwrap();
        loop {
            match progress {
                ServerProgress::Done(response) => {
                    let emitted = response
                        .emitted_events
                        .iter()
                        .map(|e| {
                            format!("{}:{}", e.event, serde_json::to_string(&e.payload).unwrap())
                        })
                        .collect();
                    return (sites, emitted);
                }
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match pending.request {
                                IoRequest::CallService { site, .. } => {
                                    sites.push(site.unwrap().entity_id);
                                    IoAnswer::Service(Ok(from_json_value(&json!({ "ok": true }))
                                    .unwrap()))
                                }
                                other => panic!("unexpected ask {other:?}"),
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).unwrap();
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
    }

    fn support_schema(program: Json) -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&program).unwrap()
    }

    #[test]
    fn a_keyed_ask_is_stamped_with_its_row_and_its_completion_lands_on_that_row() {
        let (sites, emitted) = run(program(), json!({ "key": "A", "n": 1 }));
        assert_eq!(sites, ["A"]);
        assert!(
            emitted
                .iter()
                .any(|e| e.starts_with("DONE_SEEN") && e.contains("\"A\"")),
            "{emitted:?}"
        );
    }

    #[test]
    fn control_without_a_key_clause_the_ask_is_stamped_with_the_singleton() {
        let mut p = program();
        p["orbitals"][1]["traits"][0]["listens"] = json!([listen("SEND", "SEND", "Caller", None)]);
        let (sites, _) = run(p, json!({ "key": "A", "n": 1 }));
        assert_eq!(
            sites,
            [orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string()]
        );
    }

    #[test]
    fn a_row_with_a_deferred_ask_is_kept_until_the_completion_lands_then_dropped_when_quiet() {
        let mut p = program();
        let call = json!(["call-service", "svc", "work", {}, { "key": "@payload.key", "emit": { "success": "DONE", "failure": "FAILED" } }]);
        p["orbitals"][1]["traits"][0]["stateMachine"]["transitions"] = json!([
            { "from": "idle", "to": "idle", "event": "SEND", "effects": [call] },
            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "DONE_SEEN", { "key": "@entity.id" }]] }
        ]);
        let server = mounted(p);
        let go = caller_request("GO", json!({ "key": "A", "n": 1 }));
        let mut progress = server.start("CallerOrbital", go).unwrap();
        loop {
            match progress {
                ServerProgress::Done(_) => break,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: IoAnswer::ServiceDeferred,
                        })
                        .collect();
                    progress = server.resume(flight, replies).unwrap();
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
        let held = |server: &EmbeddedServer| held(server, "A");
        assert_eq!(
            held(&server).as_deref(),
            Some("idle"),
            "idle with default fields, yet the deferred ask keeps the row"
        );
        let done = orbital_core_runtime::effects::response::EventRequest {
            event: "DONE".to_string(),
            target_trait: Some("PerKey".to_string()),
            entity_id: Some("A".to_string()),
            payload: Some(val(json!({ "key": "A" }))),
            client_id: Some(TAB.to_string()),
            ..Default::default()
        };
        match server.start("SlotOrbital", done).unwrap() {
            ServerProgress::Done(response) => {
                assert!(response
                    .emitted_events
                    .iter()
                    .any(|e| e.event == "DONE_SEEN"));
            }
            _ => panic!("the completion needs no host ask"),
        }
        assert_eq!(
            held(&server),
            None,
            "the completion landed and the quiet row was dropped"
        );
    }

    fn tab_request(event: &str, payload: Json, delivery: Option<Json>) -> orbital_core_runtime::effects::response::EventRequest {
        orbital_core_runtime::effects::response::EventRequest {
            event: event.to_string(),
            target_trait: Some("PerKey".to_string()),
            entity_id: Some("Z".to_string()),
            payload: Some(val(payload)),
            delivery: delivery.map(|d| from_json_value(&d).unwrap()),
            client_id: Some(TAB.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn a_direct_seed_of_an_absent_keyed_row_keeps_the_row_it_makes() {
        let server = mounted(schema(per_payload_key(), false));
        done(server.start("SlotOrbital", tab_request("SEND", json!({ "key": "Z", "n": 5 }), None)).unwrap());
        assert_eq!(held(&server, "Z").as_deref(), Some("busy"));
        assert_eq!(slot_rows(&server), ["Z"], "the row is not judged between ROW_INIT and its seed");
    }

    fn posted_guarded(n: i64) -> EmbeddedServer {
        let mut p = schema(per_payload_key(), false);
        p["orbitals"][0]["traits"][0]["dispatch"] = json!("client");
        let edge = &mut p["orbitals"][1]["traits"][0]["listens"][0];
        edge.as_object_mut().unwrap().remove("key");
        edge["guard"] = json!(["=", "@payload.n", 1]);
        let server = mounted(p);
        let payload = json!({ "key": "Z", "n": n });
        let record = json!({ "event": "SEND", "payload": payload.clone(), "source": { "orbital": "CallerOrbital", "trait": "Caller" } });
        done(server.start("SlotOrbital", tab_request("SEND", payload, Some(record))).unwrap());
        server
    }

    #[test]
    fn a_posted_when_is_judged_by_the_owner_the_seed_goes_to() {
        let server = posted_guarded(2);
        assert_eq!(held(&server, "Z"), None);
        assert!(slot_rows(&server).is_empty(), "a refused request makes nothing");
    }

    #[test]
    fn control_a_posted_when_that_passes_steps_at_the_owner() {
        assert_eq!(held(&posted_guarded(1), "Z").as_deref(), Some("busy"));
    }

    fn ticking_program() -> Json {
        let mut p = schema(per_payload_key(), true);
        let slot = &mut p["orbitals"][1]["traits"][0];
        slot["ticks"] = json!([{ "name": "beat", "interval": 10, "runsInBackground": true,
            "effects": [["emit", "TICKED", { "key": "@entity.id" }]] }]);
        p
    }

    fn tick_request() -> orbital_core_runtime::effects::response::EventRequest {
        orbital_core_runtime::effects::response::EventRequest {
            event: orbital_core_base::bus_event::tick_event_key("beat"),
            run_tick: Some(orbital_core_runtime::effects::RunTick {
                trait_name: "PerKey".to_string(),
                tick: "beat".to_string(),
            }),
            target_trait: Some("PerKey".to_string()),
            client_id: Some(TAB.to_string()),
            ..Default::default()
        }
    }

    fn ticked_rows(server: &EmbeddedServer, now_ms: u64) -> Vec<String> {
        server.tick_pass(now_ms);
        let fired = server.tick_pass(now_ms + 10);
        let mut keys = Vec::new();
        for _ in fired.values().flatten() {
            keys.extend(
                done(server.start("SlotOrbital", tick_request()).unwrap())
                    .emitted_events
                    .iter()
                    .filter(|e| e.event == "TICKED")
                    .filter_map(|e| {
                        e.payload
                            .as_ref()
                            .and_then(|p| p.get_path("key")).as_deref()
                            .and_then(|k| k.as_str().map(str::to_string))
                    }),
            );
        }
        keys.sort();
        keys
    }

    fn tick_emissions(server: &EmbeddedServer, now_ms: u64) -> Vec<Json> {
        server.tick_pass(now_ms);
        let fired = server.tick_pass(now_ms + 10);
        let mut emitted = Vec::new();
        for _ in fired.values().flatten() {
            emitted.extend(ticked_payloads(server));
        }
        emitted
    }

    /// What one posted `beat` emits as `TICKED`.
    fn ticked_payloads(server: &EmbeddedServer) -> Vec<Json> {
        done(server.start("SlotOrbital", tick_request()).unwrap())
            .emitted_events
            .iter()
            .filter(|e| e.event == "TICKED")
            .map(|e| serde_json::to_value(&e.payload).unwrap())
            .collect()
    }

    fn gated_ticking_program(applies_to: Json) -> Json {
        let mut p = ticking_program();
        let call = json!(["call-service", "svc", "work", {}, { "key": "@payload.key", "emit": { "success": "DONE", "failure": "FAILED" } }]);
        let trait_def = &mut p["orbitals"][1]["traits"][0];
        trait_def["ticks"] = json!([{ "name": "beat", "interval": 10, "runsInBackground": true,
            "appliesTo": applies_to,
            "effects": [["emit", "TICKED", { "key": "@entity.id", "val": "@entity.val" }]] }]);
        trait_def["stateMachine"]["transitions"] = json!([
            { "from": "idle", "to": "busy", "event": "SEND", "effects": [["set", "@entity.val", "@payload.n"], call] },
            { "from": "busy", "to": "idle", "event": "REPLY", "effects": [] }
        ]);
        p
    }

    fn one_busy_one_idle(applies_to: Json) -> EmbeddedServer {
        let server = mounted(gated_ticking_program(applies_to));
        run_deferring(&server, "GO", json!({ "key": "A", "n": 7 }));
        run_deferring(&server, "BACK", json!({ "key": "A" }));
        run_deferring(&server, "GO", json!({ "key": "B", "n": 9 }));
        assert_eq!(held(&server, "A").as_deref(), Some("idle"));
        assert_eq!(held(&server, "B").as_deref(), Some("busy"));
        server
    }

    // The tick is posted for the viewer whose dispatches made the rows busy: the clock's own firing is the program's, and
    // is due by the program's rows.
    #[test]
    fn a_keyed_tick_judges_applies_to_on_each_row_s_own_state_and_reads_that_row() {
        let server = one_busy_one_idle(json!(["busy"]));
        let emitted = ticked_payloads(&server);
        assert_eq!(emitted.len(), 1, "only the busy row ticks: {emitted:?}");
        assert_eq!(emitted[0]["key"], json!("B"), "{emitted:?}");
        assert_eq!(emitted[0]["val"].as_f64(), Some(9.0), "reads B's own entity: {emitted:?}");
    }

    #[test]
    fn control_a_keyed_tick_applies_to_idle_fires_for_the_idle_row_only() {
        let server = one_busy_one_idle(json!(["idle"]));
        let emitted = tick_emissions(&server, 0);
        assert_eq!(emitted.len(), 1, "{emitted:?}");
        assert_eq!(emitted[0]["key"], json!("A"), "{emitted:?}");
        assert_eq!(emitted[0]["val"].as_f64(), Some(7.0), "{emitted:?}");
    }

    #[test]
    fn a_keyed_tick_with_no_rows_does_not_fire_on_the_singleton() {
        let server = mounted(ticking_program());
        assert!(slot_rows(&server).is_empty());
        let emitted = tick_emissions(&server, 0);
        assert!(emitted.is_empty(), "no rows, no tick: {emitted:?}");
    }

    #[test]
    fn control_a_non_keyed_runtime_entity_with_no_rows_ticks_once_on_the_singleton() {
        let mut p = schema(None, false);
        p["orbitals"][1]["traits"][0]["ticks"] = json!([{ "name": "beat", "interval": 10, "runsInBackground": true,
            "effects": [["emit", "TICKED", { "key": "@entity.id" }]] }]);
        let server = mounted(p);
        let emitted = tick_emissions(&server, 0);
        assert_eq!(emitted.len(), 1, "EXEC-TICK-5 singleton tick: {emitted:?}");
    }

    fn slot_rows(server: &EmbeddedServer) -> Vec<String> {
        rows_of(server.kernel().entity_source().as_ref())
    }

    fn rows_of(source: &dyn EntitySource) -> Vec<String> {
        let mut ids: Vec<String> = source
            .list("Slot")
            .unwrap()
            .iter()
            .filter_map(|r| {
                r.get_path("id").as_deref()
                    .and_then(|v| v.as_str().map(str::to_string))
            })
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn a_ticking_keyed_row_whose_run_ended_is_dropped_and_its_tick_never_fires_again() {
        let server = mounted(ticking_program());
        let keys = ["k0", "k1", "k2", "k3", "k4"];
        for key in keys {
            done(
                server
                    .start(
                        "CallerOrbital",
                        caller_request("GO", json!({ "key": key, "n": 1 })),
                    )
                    .unwrap(),
            );
        }
        assert_eq!(slot_rows(&server), keys, "every busy row is held");
        assert_eq!(ticked_rows(&server, 0), keys, "each busy row ticks once");
        for key in keys {
            done(
                server
                    .start(
                        "CallerOrbital",
                        caller_request("BACK", json!({ "key": key })),
                    )
                    .unwrap(),
            );
        }
        assert!(
            slot_rows(&server).is_empty(),
            "every ended run released its row"
        );
        for key in keys {
            assert_eq!(held(&server, key), None, "{key}");
        }
        assert!(
            ticked_rows(&server, 1000).is_empty(),
            "no tick fires for a dropped row"
        );
        assert!(ticked_rows(&server, 2000).is_empty(), "nor on a later pass");
    }

    #[test]
    fn control_a_ticking_row_with_a_pending_ask_keeps_its_row_and_its_tick() {
        let mut p = ticking_program();
        let call = json!(["call-service", "svc", "work", {}, { "key": "@payload.key", "emit": { "success": "DONE", "failure": "FAILED" } }]);
        p["orbitals"][1]["traits"][0]["stateMachine"]["transitions"] = json!([
            { "from": "idle", "to": "idle", "event": "SEND", "effects": [call] },
            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "DONE_SEEN", { "key": "@entity.id" }]] }
        ]);
        let server = mounted(p);
        run_deferring(&server, "GO", json!({ "key": "A", "n": 1 }));
        assert_eq!(
            held(&server, "A").as_deref(),
            Some("idle"),
            "the pending ask keeps the row"
        );
        assert_eq!(slot_rows(&server), ["A"]);
        assert_eq!(ticked_rows(&server, 0), ["A"], "its tick still fires");
        let done_request = orbital_core_runtime::effects::response::EventRequest {
            event: "DONE".to_string(),
            target_trait: Some("PerKey".to_string()),
            entity_id: Some("A".to_string()),
            payload: Some(val(json!({ "key": "A" }))),
            client_id: Some(TAB.to_string()),
            ..Default::default()
        };
        done(server.start("SlotOrbital", done_request).unwrap());
        assert_eq!(
            held(&server, "A"),
            None,
            "the completion ended the ask and the run: the row drops"
        );
        assert!(slot_rows(&server).is_empty());
        assert!(
            !ticked_rows(&server, 1000).contains(&"A".to_string()),
            "the dropped row's tick is gone"
        );
    }

    #[test]
    fn a_key_reused_after_its_ticking_row_dropped_starts_fresh_with_init_once_and_one_new_tick() {
        let server = mounted(ticking_program());
        let inited = |response: &orbital_core_runtime::effects::response::EventResponse| {
            response
                .emitted_events
                .iter()
                .filter(|e| e.event == "INITED")
                .count()
        };
        let first = done(
            server
                .start(
                    "CallerOrbital",
                    caller_request("GO", json!({ "key": "A", "n": 1 })),
                )
                .unwrap(),
        );
        assert_eq!(inited(&first), 1);
        assert_eq!(ticked_rows(&server, 0), ["A"]);
        done(
            server
                .start(
                    "CallerOrbital",
                    caller_request("BACK", json!({ "key": "A" })),
                )
                .unwrap(),
        );
        assert!(slot_rows(&server).is_empty());
        let again = done(
            server
                .start(
                    "CallerOrbital",
                    caller_request("GO", json!({ "key": "A", "n": 2 })),
                )
                .unwrap(),
        );
        assert_eq!(inited(&again), 1, "INIT runs once for the fresh row");
        assert_eq!(slot_rows(&server), ["A"]);
        assert_eq!(
            ticked_rows(&server, 1000),
            ["A"],
            "exactly one tick for the reborn row"
        );
    }

    fn cancelling_program() -> Json {
        let mut p = program();
        let call = json!(["call-service", "svc", "work", {}, { "key": "@payload.key", "emit": { "success": "DONE", "failure": "FAILED" } }]);
        p["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "idle", "to": "idle", "event": "STOP", "effects": [["emit", "CANCEL", { "key": "@payload.key" }]] }));
        p["orbitals"][1]["traits"][0]["listens"]
            .as_array_mut()
            .unwrap()
            .push(listen("CANCEL", "CANCEL", "Caller", per_payload_key()));
        p["orbitals"][1]["traits"][0]["stateMachine"]["transitions"] = json!([
            { "from": "idle", "to": "idle", "event": "SEND", "effects": [call] },
            { "from": "idle", "to": "idle", "event": "CANCEL", "effects": [["cancel-call", "@payload.key"]] }
        ]);
        p
    }

    fn run_deferring(server: &EmbeddedServer, event: &str, payload: Json) {
        let mut progress = server
            .start("CallerOrbital", caller_request(event, payload))
            .unwrap();
        loop {
            match progress {
                ServerProgress::Done(_) => return,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match pending.request {
                                IoRequest::CancelCall { .. } => IoAnswer::Cancelled(Ok(())),
                                _ => IoAnswer::ServiceDeferred,
                            },
                        })
                        .collect();
                    progress = server.resume(flight, replies).unwrap();
                }
                ServerProgress::Queued { ticket } => panic!("queued {ticket}"),
            }
        }
    }

    fn held(server: &EmbeddedServer, row: &str) -> Option<String> {
        server
            .kernel()
            .host_turn(Some(TAB)).get_state("PerKey", Some(row))
            .map(|s| s.current_state)
    }

    #[test]
    fn a_cancel_call_of_the_rows_own_key_ends_its_pending_ask_and_the_quiet_row_drops() {
        let server = mounted(cancelling_program());
        run_deferring(&server, "GO", json!({ "key": "A", "n": 1 }));
        assert_eq!(
            held(&server, "A").as_deref(),
            Some("idle"),
            "the pending ask keeps the row"
        );
        run_deferring(&server, "STOP", json!({ "key": "A" }));
        assert_eq!(
            held(&server, "A"),
            None,
            "the cancelled ask no longer keeps the row"
        );
    }

    #[test]
    fn control_a_cancel_of_another_key_leaves_the_pending_ask_and_its_row() {
        let server = mounted(cancelling_program());
        run_deferring(&server, "GO", json!({ "key": "A", "n": 1 }));
        run_deferring(&server, "STOP", json!({ "key": "B" }));
        assert_eq!(
            held(&server, "A").as_deref(),
            Some("idle"),
            "A's ask is still pending"
        );
        assert_eq!(
            held(&server, "B"),
            None,
            "B had nothing pending and is quiet"
        );
    }

    // A `cancel-call` names the caller's own call of that key (EXEC-QUEUE-10), so row B's cancel of "A" ends nothing of A's.
    #[test]
    fn another_rows_cancel_call_of_the_same_key_leaves_the_rows_pending_ask() {
        let mut p = cancelling_program();
        let arms = p["orbitals"][1]["traits"][0]["stateMachine"]["transitions"]
            .as_array_mut()
            .unwrap();
        arms[1] = json!({ "from": "idle", "to": "idle", "event": "CANCEL", "effects": [["cancel-call", "A"]] });
        let server = mounted(p);
        run_deferring(&server, "GO", json!({ "key": "A", "n": 1 }));
        run_deferring(&server, "STOP", json!({ "key": "B" }));
        assert_eq!(
            held(&server, "A").as_deref(),
            Some("idle"),
            "B's cancel names B's own call, so A's is still pending"
        );
    }

    #[test]
    fn the_end_of_a_rows_stream_ends_its_pending_ask_and_the_quiet_row_drops() {
        let server = mounted(cancelling_program());
        run_deferring(&server, "GO", json!({ "key": "A", "n": 1 }));
        assert_eq!(
            held(&server, "A").as_deref(),
            Some("idle"),
            "the open stream keeps the row"
        );
        server.kernel().host_turn(Some(TAB)).end_keyed_ask("PerKey", "A", "A").unwrap();
        assert_eq!(
            held(&server, "A"),
            None,
            "the stream ended, so the quiet row is dropped"
        );
    }

    #[test]
    fn control_the_end_of_another_key_leaves_the_rows_pending_ask() {
        let server = mounted(cancelling_program());
        run_deferring(&server, "GO", json!({ "key": "A", "n": 1 }));
        server
            .kernel()
            .host_turn(Some(TAB)).end_keyed_ask("PerKey", "A", "other")
            .unwrap();
        server.kernel().host_turn(Some(TAB)).end_keyed_ask("PerKey", "B", "A").unwrap();
        assert_eq!(
            held(&server, "A").as_deref(),
            Some("idle"),
            "A's own key has not ended"
        );
    }

    #[test]
    fn a_keyed_row_belongs_to_the_session_that_made_it_and_goes_with_it() {
        let server = EmbeddedServer::new(support_schema(schema(per_payload_key(), false))).unwrap();
        let stream = server.open_session_stream("tab-a");
        crate::support::mount_session(&server, "CallerOrbital", "tab-a");
        let go = orbital_core_runtime::effects::response::EventRequest {
            event: "GO".to_string(),
            target_trait: Some("Caller".to_string()),
            payload: Some(val(json!({ "key": "A", "n": 1 }))),
            client_id: Some("tab-a".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            server.start("CallerOrbital", go).unwrap(),
            ServerProgress::Done(_)
        ));
        assert!(
            server
                .kernel()
                .frame_sessions()
                .contains(&"tab-a".to_string()),
            "the busy row's frame is the session's"
        );
        assert!(server.close_session_stream(stream));
        assert!(
            !server
                .kernel()
                .frame_sessions()
                .contains(&"tab-a".to_string()),
            "ending the session dropped its keyed row"
        );
    }

    fn done(progress: ServerProgress) -> orbital_core_runtime::effects::response::EventResponse {
        match progress {
            ServerProgress::Done(response) => response,
            _ => panic!("the dispatch needs no host ask"),
        }
    }

    fn caller_request(
        event: &str,
        payload: Json,
    ) -> orbital_core_runtime::effects::response::EventRequest {
        orbital_core_runtime::effects::response::EventRequest {
            event: event.to_string(),
            target_trait: Some("Caller".to_string()),
            payload: Some(val(payload)),
            client_id: Some(TAB.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn a_keyed_rows_emit_carries_its_row_in_the_stamp_and_its_drop_is_reported_as_a_frame_removal()
    {
        let server = mounted(schema(per_payload_key(), false));
        let sent = done(
            server
                .start(
                    "CallerOrbital",
                    caller_request("GO", json!({ "key": "A", "n": 1 })),
                )
                .unwrap(),
        );
        let stamp = sent
            .emitted_events
            .iter()
            .find(|e| e.event == "SENT")
            .and_then(|e| e.source.clone())
            .unwrap();
        assert_eq!(stamp.instance_key.as_deref(), Some("A"));
        let caller = sent
            .emitted_events
            .iter()
            .find(|e| e.event == "SEND")
            .and_then(|e| e.source.clone())
            .unwrap();
        assert_eq!(
            caller.instance_key, None,
            "an unkeyed emitter carries no row"
        );
        let frame = |ops: &[orbital_core_runtime::effects::FrameOp]| {
            ops.iter().find_map(|op| match op {
                orbital_core_runtime::effects::FrameOp::Del { frame } => Some(frame.clone()),
                _ => None,
            })
        };
        assert_eq!(
            frame(
                &sent
                    .frames
                    .as_ref()
                    .map(|f| f.ops.clone())
                    .unwrap_or_default()
            ),
            None
        );
        let replied = done(
            server
                .start(
                    "CallerOrbital",
                    caller_request("BACK", json!({ "key": "A" })),
                )
                .unwrap(),
        );
        let ops = replied.frames.expect("the drop is reported").ops;
        assert_eq!(frame(&ops).as_deref(), Some("PerKey\u{1e}A"), "{ops:?}");
    }

    #[test]
    fn a_held_rows_seed_at_its_owner_does_not_remake_its_deleted_row() {
        let server = mounted(schema(per_payload_key(), true));
        done(server.start("SlotOrbital", tab_request("SEND", json!({ "key": "Z", "n": 5 }), None)).unwrap());
        server.kernel().entity_source().delete("Slot", "Z").unwrap();
        let again = done(server.start("SlotOrbital", tab_request("AGAIN", json!({}), None)).unwrap());
        assert!(again.emitted_events.iter().any(|e| e.event == "AGAINED"), "the held instance still steps");
        assert!(again.emitted_events.iter().all(|e| e.event != "INITED"), "a held instance is not made again");
        assert!(slot_rows(&server).is_empty());
    }

    #[test]
    fn control_an_unheld_rows_seed_at_its_owner_makes_the_row_and_runs_init() {
        let server = mounted(schema(per_payload_key(), true));
        let sent = done(server.start("SlotOrbital", tab_request("SEND", json!({ "key": "Z", "n": 5 }), None)).unwrap());
        assert!(sent.emitted_events.iter().any(|e| e.event == "INITED"));
        assert_eq!(slot_rows(&server), ["Z"]);
    }

    /// The Slot rows left after a tab's `PerKey` row `Z` goes with its session, `Holder` of the program holding `Z` or not.
    fn rows_after_the_tab_ends(program_holds: bool) -> Vec<String> {
        let mut program = schema(per_payload_key(), false);
        program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "idle", "to": "idle", "event": "SAY_HOLD", "effects": [["emit", "HOLD", { "key": "@payload.key" }]] }));
        program["orbitals"][1]["traits"].as_array_mut().unwrap().push(json!({
            "name": "Holder", "linkedEntity": "Slot",
            "listens": [listen("HOLD", "HOLD", "Caller", per_payload_key())],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "held" }],
                "transitions": [{ "from": "idle", "to": "held", "event": "HOLD", "effects": [["set", "@entity.val", 9]] }] }
        }));
        let server = EmbeddedServer::new(support_schema(program)).unwrap();
        let stream = server.open_session_stream(TAB);
        crate::support::mount_session(&server, "CallerOrbital", TAB);
        if program_holds {
            crate::support::door::run(&server.kernel().program_turn(), "Caller", None, "SAY_HOLD", val(json!({ "key": "Z" }))).unwrap();
        }
        done(server.start("CallerOrbital", caller_request("GO", json!({ "key": "Z", "n": 1 }))).unwrap());
        assert!(server.close_session_stream(stream));
        slot_rows(&server)
    }

    #[test]
    fn a_sessions_end_keeps_the_row_another_linked_trait_still_holds() {
        assert_eq!(rows_after_the_tab_ends(true), ["Z"]);
    }

    #[test]
    fn control_a_sessions_end_deletes_the_row_only_it_held() {
        assert!(rows_after_the_tab_ends(false).is_empty());
    }
}

// G-ORBITAL-CORE-217: a delivery from a keyed row to a listener with no `per` clause steps the listener's singleton
// frame, never a row named after the keyed row (EXEC-STEP-1a: "An edge with no `per` clause behaves as before").
mod unkeyed_listener_of_a_keyed_row {
    use super::*;

    fn program(tally_key: Option<Json>) -> Json {
        let mut p = schema(per_payload_key(), false);
        let caller = &mut p["orbitals"][0]["traits"][0];
        caller["stateMachine"]["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "tallied" }]);
        caller["stateMachine"]["transitions"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "idle", "to": "tallied", "event": "TALLY", "effects": [["emit", "TALLIED", {}], ["emit", "RECOUNT", {}]] }));
        caller["stateMachine"]["states"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "counted" }));
        caller["stateMachine"]["transitions"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "tallied", "to": "counted", "event": "RECOUNT", "effects": [] }));
        let mut edge = json!({ "event": "REPLIED", "triggers": "TALLY", "source": { "kind": "orbital", "orbital": "SlotOrbital", "trait": "PerKey" } });
        if let Some(key) = tally_key {
            edge["key"] = key;
        }
        caller["listens"].as_array_mut().unwrap().push(edge);
        p["orbitals"].as_array_mut().unwrap().push(json!({
            "name": "WatchOrbital",
            "entity": { "name": "Watch", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Watcher", "linkedEntity": "Watch",
                "listens": [{ "event": "TALLIED", "triggers": "SEEN", "source": { "kind": "orbital", "orbital": "CallerOrbital", "trait": "Caller" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
                    "transitions": [{ "from": "idle", "to": "seen", "event": "SEEN", "effects": [] }] }
            }]
        }));
        p
    }

    fn kernel_of(p: Json) -> std::sync::Arc<RuntimeKernel> {
        crate::support::TestKernel::server()
            .source(Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>)
            .build(p)
    }

    fn reply_on_row(k: &RuntimeKernel, row: &str) {
        run(&k.program_turn(), "PerKey", Some(row), "REPLY", val(json!({ "key": row })))
            .unwrap();
    }

    fn caller_state(k: &RuntimeKernel, row: Option<&str>) -> Option<String> {
        k.program_turn().get_state("Caller", row).map(|s| s.current_state)
    }

    #[test]
    fn a_keyed_rows_emit_reaches_an_unkeyed_listener_on_its_singleton_frame() {
        let k = kernel_of(program(None));
        go(&k, json!("A"), 1);
        assert_eq!(state(&k, Some("A")).as_deref(), Some("busy"));
        reply_on_row(&k, "A");
        assert_eq!(
            caller_state(&k, None).as_deref(),
            Some("counted"),
            "the singleton Caller heard REPLIED, and its own RECOUNT stayed on the singleton"
        );
        assert!(
            caller_state(&k, Some("A")).is_none_or(|s| s == "idle"),
            "no Caller row named after the keyed row stepped"
        );
    }

    #[test]
    fn a_second_hop_from_the_singleton_also_steps_the_next_singleton() {
        let k = kernel_of(program(None));
        go(&k, json!("A"), 1);
        reply_on_row(&k, "A");
        assert_eq!(
            k.program_turn().get_state("Watcher", None).map(|s| s.current_state).as_deref(),
            Some("seen"),
            "Caller's emit, made on its singleton in a dispatch a keyed row started, reaches Watcher's singleton"
        );
        assert_ne!(
            k.program_turn().get_state("Watcher", Some("A")).map(|s| s.current_state).as_deref(),
            Some("seen")
        );
    }

    #[test]
    fn control_a_keyed_listener_of_a_keyed_rows_emit_steps_its_own_row() {
        let k = kernel_of(program(Some(json!("@payload.key"))));
        go(&k, json!("A"), 1);
        reply_on_row(&k, "A");
        assert_eq!(caller_state(&k, Some("A")).as_deref(), Some("counted"), "the keyed row's own RECOUNT stays on that row");
        assert_ne!(caller_state(&k, None).as_deref(), Some("counted"));
    }
}

// G-ORBITAL-CORE-216: when a `per` key does not evaluate to a row, the listen's `when` guard is judged on the source
// payload first (the trait's initial state); a delivery the guard rules out is dropped, never refused.
mod guard_before_key {
    use super::*;

    fn guarded_kernel() -> std::sync::Arc<RuntimeKernel> {
        let mut program = schema(per_payload_key(), false);
        program["orbitals"][1]["traits"][0]["listens"][0]["guard"] = json!(["=", "@payload.n", 1]);
        crate::support::TestKernel::server().build(program)
    }

    #[test]
    fn a_guard_that_rules_the_delivery_out_drops_it_even_with_an_empty_key() {
        let k = guarded_kernel();
        let emitted = go(&k, json!(""), 2);
        assert!(named(&emitted, "WAS_REJECTED").is_empty(), "{emitted:?}");
        assert_eq!(state(&k, None), None);
    }

    #[test]
    fn control_a_guard_that_passes_still_refuses_an_empty_key() {
        let k = guarded_kernel();
        let emitted = go(&k, json!(""), 1);
        assert_eq!(named(&emitted, "WAS_REJECTED"), [json!({ "reason": "key-invalid" })], "{emitted:?}");
    }

    #[test]
    fn control_a_guard_that_rules_out_with_no_rejection_listener_does_not_fail_the_dispatch() {
        let mut program = schema(per_payload_key(), false);
        program["orbitals"][0]["traits"][0]["listens"] = json!([]);
        program["orbitals"][1]["traits"][0]["listens"][0]["guard"] = json!(["=", "@payload.n", 1]);
        let k = crate::support::TestKernel::server().build(program);
        assert!(run(&k.program_turn(), "Caller", None, "GO", val(json!({ "key": "", "n": 2 }))).is_ok());
    }
}

// EXEC-STEP-1a: a request that names no row, addressed to a trait whose declared `per` listen triggers its event, steps
// the row that listen names over the request's payload, as the listen delivery would.
fn input_request(trait_name: &str, event: &str, payload: Json, entity_id: Option<&str>) -> orbital_core_runtime::effects::response::EventRequest {
    orbital_core_runtime::effects::response::EventRequest {
        event: event.to_string(),
        payload: Some(val(payload)),
        target_trait: Some(trait_name.to_string()),
        entity_id: entity_id.map(str::to_string),
        ..Default::default()
    }
}

fn request(k: &RuntimeKernel, req: &orbital_core_runtime::effects::response::EventRequest) -> (Option<String>, Vec<(String, Json)>) {
    let turn = k.program_turn();
    let row = turn.seed_carried_request(req);
    let target = req.target_trait.clone().unwrap_or_default();
    let out = emits(&run(&turn, &target, row.as_deref(), &req.event, req.payload.clone().unwrap_or(Value::Null)).unwrap());
    (row, out)
}

#[test]
fn a_request_naming_no_row_steps_the_row_its_per_listen_names() {
    let (k, cache) = kernel(per_payload_key(), true);
    let (row, out) = request(&k, &input_request("PerKey", "SEND", json!({ "key": "A", "n": 4 }), None));
    assert_eq!(row.as_deref(), Some("A"));
    assert_eq!(named(&out, "INITED"), [json!({ "key": "A" })], "first use runs INIT on the row: {out:?}");
    assert_eq!(named(&out, "SENT"), [json!({ "key": "A", "val": 4 })]);
    assert_eq!(rows(&cache), ["A"]);
    assert_eq!(state(&k, Some("A")).as_deref(), Some("busy"));
    assert_eq!(state(&k, None), None, "the default row never steps");
    let (_, replied) = request(&k, &input_request("PerKey", "REPLY", json!({ "key": "A" }), None));
    assert_eq!(named(&replied, "REPLIED"), [json!({ "key": "A", "val": 4 })], "the same key reaches the same row");
}

#[test]
fn control_a_request_naming_its_row_keeps_it() {
    let (k, _) = kernel(per_payload_key(), false);
    let (row, out) = request(&k, &input_request("PerKey", "SEND", json!({ "key": "A", "n": 1 }), Some("Z")));
    assert_eq!(row.as_deref(), Some("Z"));
    assert_eq!(named(&out, "SENT"), [json!({ "key": "Z", "val": 1 })]);
}

#[test]
fn control_a_trait_without_a_per_listen_keeps_the_default_row() {
    let (k, _) = kernel(None, false);
    let (row, out) = request(&k, &input_request("PerKey", "SEND", json!({ "key": "A", "n": 1 }), None));
    assert_eq!(row, None);
    assert_eq!(named(&out, "SENT").len(), 1, "{out:?}");
    assert_eq!(state(&k, None).as_deref(), Some("busy"));
}

#[test]
fn control_an_event_no_per_listen_triggers_keeps_the_default_row() {
    let (k, _) = kernel(per_payload_key(), false);
    let (row, _) = request(&k, &input_request("Caller", "GO", json!({ "key": "A", "n": 1 }), None));
    assert_eq!(row, None);
}

#[test]
fn an_addressed_dispatch_to_a_keyed_input_steps_the_row_its_per_listen_names() {
    let (k, _) = kernel(per_payload_key(), false);
    let payload = val(json!({ "key": "A", "n": 3 }));
    let row = k.program_turn().addressed_dispatch_row("PerKey", "SEND", &payload);
    assert_eq!(row, "A");
    let emitted = emits(&run(&k.program_turn(), "PerKey", Some(row.as_str()), "SEND", payload).unwrap());
    assert_eq!(named(&emitted, "SENT"), [json!({ "key": "A", "val": 3 })], "{emitted:?}");
}

#[test]
fn control_an_addressed_dispatch_to_an_input_with_no_per_listen_stays_on_the_singleton() {
    let (k, _) = kernel(per_payload_key(), false);
    assert_eq!(k.program_turn().addressed_dispatch_row("Caller", "GO", &val(json!({ "key": "A" }))), orbital_core_runtime::process_result::RUNTIME_SINGLETON);
}

fn host_keyed_program(init: bool) -> Json {
    let mut arms = vec![
        json!({ "from": "idle", "to": "asking", "event": "SEND", "effects": [["fetch", "Note", { "emit": { "success": "GOT", "failure": "MISSED" } }]] }),
        json!({ "from": "asking", "to": "idle", "event": "GOT", "effects": [["emit", "DONE", { "key": "@entity.id" }]] }),
        json!({ "from": "asking", "to": "idle", "event": "MISSED", "effects": [["emit", "DONE", { "key": "@entity.id" }]] }),
    ];
    if init {
        arms.push(json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }));
    }
    json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        { "name": "CallerOrbital", "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Caller", "linkedEntity": "Call", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
              { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SEND", { "key": "@payload.key" }]] }] } }] },
        { "name": "SlotOrbital", "entity": { "name": "Slot", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }],
              "read_policy": ["=", "@user.program", true], "create_policy": ["=", "@user.program", true],
              "update_policy": ["=", "@user.program", true], "delete_policy": ["=", "@user.program", true] },
          "traits": [{ "name": "PerKey", "linkedEntity": "Slot",
              "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
              "listens": [listen("SEND", "SEND", "Caller", per_payload_key())],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": arms } }] },
        { "name": "Notes", "entity": { "name": "Note", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }],
              "read_policy": ["=", "@user.program", true] },
          "traits": [{ "name": "NoteKeeper", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }
    ] })
}

fn run_against_a_pausing_host(init: bool) -> Result<Vec<(String, Json)>, String> {
    use orbital_core_runtime::resumable::{BlockingHost, IoRequest};
    let k = RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        Default::default(),
    );
    k.register_schema(serde_json::from_value(host_keyed_program(init)).unwrap()).unwrap();
    let host_rows = InMemoryEntityCache::new();
    let row = k.program_turn().addressed_dispatch_row("PerKey", "SEND", &val(json!({ "key": "u1|call-1" })));
    let _sink = crate::support::hosted(&k, Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| BlockingHost { source: &host_rows, service: None, substrate: None }.answer(request))));
    let outcomes = run(&k.program_turn(), "PerKey", Some(row.as_str()), "SEND", val(json!({ "key": "u1|call-1" })))
        .map_err(|e| format!("{e:?}"))?;
    Ok(emits(&outcomes))
}

#[test]
fn a_keyed_input_dispatched_by_address_against_a_pausing_host_replays_its_row_check_the_same_way() {
    let emitted = run_against_a_pausing_host(true).unwrap();
    assert_eq!(named(&emitted, "DONE"), [json!({ "key": "u1|call-1" })], "{emitted:?}");
}

#[test]
fn control_a_keyed_input_with_no_init_arm_dispatched_by_address_against_a_pausing_host_answers_on_its_row() {
    let emitted = run_against_a_pausing_host(false).unwrap();
    assert_eq!(named(&emitted, "DONE"), [json!({ "key": "u1|call-1" })], "{emitted:?}");
}

/// The Slot program with a second keyed trait `Holder` on the same entity: HOLD moves its row to `held`, PEEK reads it.
fn two_keyed_traits_kernel() -> (std::sync::Arc<RuntimeKernel>, Arc<InMemoryEntityCache>) {
    let mut program = schema(per_payload_key(), false);
    let caller = program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    for (event, told) in [("SAY_HOLD", "HOLD"), ("SAY_PEEK", "PEEK")] {
        caller.push(json!({ "from": "idle", "to": "idle", "event": event, "effects": [["emit", told, { "key": "@payload.key" }]] }));
    }
    program["orbitals"][1]["traits"].as_array_mut().unwrap().push(json!({
        "name": "Holder", "linkedEntity": "Slot",
        "listens": [listen("HOLD", "HOLD", "Caller", per_payload_key()), listen("PEEK", "PEEK", "Caller", per_payload_key())],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "held" }], "transitions": [
            { "from": "idle", "to": "held", "event": "HOLD", "effects": [["set", "@entity.val", 9]] },
            { "from": "held", "to": "held", "event": "PEEK", "effects": [["emit", "PEEKED", { "key": "@entity.id", "val": "@entity.val" }]] }
        ] }
    }));
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = crate::support::TestKernel::server().source(cache.clone() as Arc<dyn EntitySource>).build(program);
    (k, cache)
}

fn caller_says(k: &RuntimeKernel, event: &str, key: &str) -> Vec<(String, Json)> {
    emits(&run(&k.program_turn(), "Caller", None, event, val(json!({ "key": key }))).unwrap())
}

#[test]
fn a_quiet_traits_drop_keeps_the_row_another_trait_still_holds() {
    let (k, cache) = two_keyed_traits_kernel();
    caller_says(&k, "SAY_HOLD", "k1");
    go(&k, json!("k1"), 1);
    back(&k, json!("k1"));
    assert_eq!(state(&k, Some("k1")), None, "PerKey went quiet and was dropped");
    assert_eq!(k.program_turn().get_state("Holder", Some("k1")).map(|s| s.current_state).as_deref(), Some("held"));
    assert_eq!(rows(&cache), ["k1"], "Holder's row was deleted under it");
    let peeked = caller_says(&k, "SAY_PEEK", "k1");
    assert_eq!(named(&peeked, "PEEKED"), [json!({ "key": "k1", "val": 9 })], "{peeked:?}");
}

#[test]
fn control_the_only_quiet_traits_drop_deletes_the_row() {
    let (k, cache) = two_keyed_traits_kernel();
    go(&k, json!("k1"), 1);
    assert_eq!(rows(&cache), ["k1"]);
    back(&k, json!("k1"));
    assert_eq!(state(&k, Some("k1")), None);
    assert_eq!(rows(&cache), Vec::<String>::new());
}
