// EXEC-QUEUE-4: every delivery runs, an exact repeat included; the cascade caps alone bound a cycle, and say so.

use orbital_core_base::json_value::from_json_value;
use {orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache}, orbital_core_runtime::kernel::{RuntimeKernel, CROSS_TRAIT_CASCADE_CAP, CROSS_TRAIT_DISPATCH_CAP}};
use {orbital_core_runtime::effects::response::EventResponse, orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};
use std::sync::Arc;

/// `Fanner` re-triggers its own `STEP` from every `STEP_NEXT` it emits.
fn fanner(transitions: Json, states: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Fanner",
                "listens": [{ "event": "STEP_NEXT", "triggers": "STEP", "source": { "kind": "trait", "trait": "Fanner" } }],
                "stateMachine": { "states": states, "transitions": transitions }
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn one_state() -> Json {
    json!([{ "name": "searching", "isInitial": true }])
}

fn executed_steps(kernel: &RuntimeKernel, payload: Json) -> usize {
    let payload: Value = from_json_value(&payload).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Fanner", None, "STEP", payload)
        .unwrap()
        .iter()
        .filter(|(t, r)| t == "Fanner" && r.executed)
        .count()
}

#[test]
fn a_decrementing_fan_out_delivers_every_step() {
    let kernel = fanner(
        json!([{ "from": "searching", "to": "searching", "event": "STEP",
                 "guard": [">", "@payload.remaining", 0],
                 "effects": [["emit", "STEP_NEXT", { "remaining": ["-", "@payload.remaining", 1] }]] }]),
        one_state(),
    );
    assert_eq!(executed_steps(&kernel, json!({ "remaining": 3 })), 3);
}

#[test]
fn the_same_payload_from_a_new_state_is_new_work() {
    let kernel = fanner(
        json!([
            { "from": "idle", "to": "busy", "event": "STEP", "effects": [["emit", "STEP_NEXT", { "k": 1 }]] },
            { "from": "busy", "to": "busy", "event": "STEP" }
        ]),
        json!([{ "name": "idle", "isInitial": true }, { "name": "busy" }]),
    );
    assert_eq!(executed_steps(&kernel, json!({ "k": 1 })), 2);
}

#[test]
fn a_chain_that_never_repeats_stops_at_the_cap() {
    let kernel = fanner(
        json!([{ "from": "searching", "to": "searching", "event": "STEP",
                 "effects": [["emit", "STEP_NEXT", { "n": ["+", "@payload.n", 1] }]] }]),
        one_state(),
    );
    let steps = executed_steps(&kernel, json!({ "n": 0 }));
    assert!(
        steps > 1 && steps <= CROSS_TRAIT_CASCADE_CAP + 1,
        "must terminate at the cap, ran {steps}"
    );
}

fn fanner_response(kernel: &RuntimeKernel, payload: Json) -> EventResponse {
    let payload: Value = from_json_value(&payload).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Fanner",None, "STEP", payload).unwrap();
    EventResponse::from_process_results(&outcomes, "Fanner", "STEP")
}

/// G-NEW-3 (a first sign-in's bearer check): `Binding` verifies twice in one dispatch; each time `Bearer` asks the
/// shared `Keys` with the same payload from the same state, and must hear its answer before it verifies.
fn verify_twice() -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Binding",
                  "listens": [{ "event": "VERIFIED", "triggers": "VERIFIED", "source": { "kind": "trait", "trait": "Bearer" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "first" }, { "name": "second" }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "first", "event": "GO", "effects": [["emit", "VERIFY", { "attempt": 1 }]] },
                        { "from": "first", "to": "second", "event": "VERIFIED", "effects": [["emit", "VERIFY", { "attempt": 2 }]] },
                        { "from": "second", "to": "done", "event": "VERIFIED" }
                    ] } },
                { "name": "Bearer",
                  "listens": [
                      { "event": "VERIFY", "triggers": "VERIFY", "source": { "kind": "trait", "trait": "Binding" } },
                      { "event": "KEYS_GIVEN", "triggers": "KEYS_GIVEN", "source": { "kind": "trait", "trait": "Keys" } }
                  ],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }],
                    "transitions": [
                        { "from": "idle", "to": "asking", "event": "VERIFY", "effects": [["emit", "KEYS_ASK", { "key": "bv-1", "kid": "" }]] },
                        { "from": "asking", "to": "idle", "event": "KEYS_GIVEN", "effects": [["emit", "VERIFIED", {}]] }
                    ] } },
                { "name": "Keys",
                  "listens": [{ "event": "KEYS_ASK", "triggers": "KEYS_ASK", "source": { "kind": "trait", "trait": "Bearer" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "KEYS_ASK", "effects": [["emit", "KEYS_GIVEN", { "key": "@payload.key" }]] }] } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

#[test]
fn a_repeated_identical_ask_to_a_shared_trait_in_one_dispatch_is_answered_each_time() {
    let kernel = verify_twice();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Binding",None, "GO", Value::Null).unwrap();
    let answered = outcomes.iter().filter(|(t, r)| t == "Keys" && r.executed).count();
    let state = |t: &str| kernel.program_turn().get_state(t, None).map(|s| s.current_state).unwrap_or_default();
    assert_eq!(answered, 2, "the second identical ask was dropped");
    assert_eq!(state("Bearer"), "idle", "the bearer still waits for its keys");
    assert_eq!(state("Binding"), "done");
}

/// Control: an exact-repeat cycle no guard ends runs to the cascade cap and is refused there, by name.
#[test]
fn control_an_exact_repeat_cycle_ends_at_the_cap_rejected_cascade_capped() {
    let kernel = fanner(
        json!([{ "from": "searching", "to": "searching", "event": "STEP",
                 "effects": [["emit", "STEP_NEXT", { "k": 1 }]] }]),
        one_state(),
    );
    let response = fanner_response(&kernel, json!({ "k": 1 }));
    let rejections = response.rejections.as_ref().expect("a runaway repeat is a rejection");
    assert_eq!(rejections[0].code, orbital_core_runtime::effects::response::TransitionRejectionCode::CascadeCapped);
    assert_eq!(rejections[0].trait_name.as_deref(), Some("Fanner"));
    assert_eq!(response.cascade_truncated, Some(vec!["Fanner".to_string()]));
}

/// JS twin: `cascade-visit-key.test.ts` "a chain that never repeats stops at the cap and says so".
#[test]
fn a_chain_stopped_at_the_cap_names_the_dropped_trait_on_the_response() {
    let kernel = fanner(
        json!([{ "from": "searching", "to": "searching", "event": "STEP",
                 "effects": [["emit", "STEP_NEXT", { "n": ["+", "@payload.n", 1] }]] }]),
        one_state(),
    );
    let response = fanner_response(&kernel, json!({ "n": 0 }));
    assert_eq!(response.cascade_truncated, Some(vec!["Fanner".to_string()]));
    assert_eq!(
        serde_json::to_value(&response).unwrap()["cascadeTruncated"],
        json!(["Fanner"])
    );
}

#[test]
fn a_chain_stopped_at_the_cap_is_rejected_cascade_capped() {
    let kernel = fanner(
        json!([{ "from": "searching", "to": "searching", "event": "STEP",
                 "effects": [["emit", "STEP_NEXT", { "n": ["+", "@payload.n", 1] }]] }]),
        one_state(),
    );
    let response = fanner_response(&kernel, json!({ "n": 0 }));
    let rejections = response.rejections.as_ref().expect("a cut chain is a rejection");
    assert_eq!(rejections.len(), 1, "{rejections:?}");
    assert_eq!(rejections[0].code, orbital_core_runtime::effects::response::TransitionRejectionCode::CascadeCapped);
    assert_eq!(rejections[0].trait_name.as_deref(), Some("Fanner"));
    assert_eq!(rejections[0].event.as_deref(), Some("STEP"));
    let error = rejections[0].error.as_deref().unwrap();
    assert!(error.contains("cascade-cap") && error.contains("2000"), "{error}");
    assert_eq!(serde_json::to_value(&response).unwrap()["rejections"][0]["code"], "cascade-capped");
}

#[test]
fn control_a_chain_that_ends_under_the_cap_is_not_rejected() {
    let kernel = fanner(
        json!([{ "from": "searching", "to": "searching", "event": "STEP",
                 "guard": [">", "@payload.remaining", 0],
                 "effects": [["emit", "STEP_NEXT", { "remaining": ["-", "@payload.remaining", 1] }]] }]),
        one_state(),
    );
    let response = fanner_response(&kernel, json!({ "remaining": 3 }));
    assert_eq!(response.rejections, None);
    assert_eq!(response.cascade_truncated, None);
}

/// `Fanner` with an entity counter `n` the guard bounds; `set` is the effect that moves the frame.
fn counting_fanner(set_value: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [
                { "name": "id", "type": "string" },
                { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Fanner",
                "listens": [{ "event": "STEP_NEXT", "triggers": "STEP", "source": { "kind": "trait", "trait": "Fanner" } }],
                "stateMachine": { "states": one_state(), "transitions": [{
                    "from": "searching", "to": "searching", "event": "STEP",
                    "guard": ["<", "@entity.n", 3],
                    "effects": [["set", "@entity.n", set_value], ["emit", "STEP_NEXT", { "k": 1 }]]
                }] }
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

#[test]
fn an_identical_payload_with_a_moved_frame_is_progress_not_a_cycle() {
    let kernel = counting_fanner(json!(["+", "@entity.n", 1]));
    assert_eq!(executed_steps(&kernel, json!({ "k": 1 })), 3);
}

/// Progress lives in the trait's persisted row (a `persist update`), never in a `set` frame.
fn persisting_fanner(n_value: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "persistent", "collection": "items", "fields": [
                { "name": "id", "type": "string" },
                { "name": "n", "type": "number", "default": 0 }
            ],
                "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true },
            "traits": [{
                "name": "Fanner", "linkedEntity": "Item",
                "listens": [{ "event": "STEP_NEXT", "triggers": "STEP", "source": { "kind": "trait", "trait": "Fanner" } }],
                "stateMachine": { "states": one_state(), "transitions": [{
                    "from": "searching", "to": "searching", "event": "STEP",
                    "guard": ["<", "@entity.n", 3],
                    "effects": [
                        ["persist", "update", "Item", { "id": "singleton", "n": n_value }],
                        ["emit", "STEP_NEXT", { "k": 1 }]
                    ]
                }] }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::config(),
    );
    kernel.register_schema(schema).unwrap();
    kernel
        .entity_source()
        .write(
            "Item",
            "singleton",
            &from_json_value::<Value>(&json!({ "id": "singleton", "n": 0 })).unwrap(),
        )
        .unwrap();
    kernel
}

#[test]
fn an_identical_payload_with_a_moved_row_is_progress_not_a_cycle() {
    let kernel = persisting_fanner(json!(["+", "@entity.n", 1]));
    assert_eq!(executed_steps(&kernel, json!({ "k": 1 })), 3);
}

/// Server reports `X` from `Source`; the client fans it through `Relay` to `Chime` (EXEC-DIST-10).
fn relay_chain() -> std::sync::Arc<RuntimeKernel> {
    let idle = json!([{ "name": "idle", "isInitial": true }]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Source", "stateMachine": { "states": idle, "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } },
                { "name": "Relay",
                  "listens": [{ "event": "X", "triggers": "GO", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": { "states": idle, "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "RING", { "heardFrom": "@event.source.trait", "heardEvent": "@event.event" }]] }] } },
                { "name": "Chime",
                  "listens": [{ "event": "RING", "triggers": "PING", "source": { "kind": "trait", "trait": "Relay" } }],
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "pinged" }],
                      "transitions": [{ "from": "idle", "to": "pinged", "event": "PING" }]
                  } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn x_from_source() -> orbital_core_runtime::effects::response::EventResponse {
    from_json_value(&json!({
        "success": true, "transitioned": true, "states": {},
        "emittedEvents": [{ "event": "X", "source": { "orbital": "Main", "trait": "Source" } }]
    }))
    .unwrap()
}

fn chime_pinged(already: &std::collections::HashSet<(String, String)>) -> bool {
    relay_chain()
        .program_turn().apply_server_response(&x_from_source(), already)
        .unwrap()
        .iter()
        .any(|(t, r)| t == "Chime" && r.executed && r.new_state == "pinged")
}

#[test]
fn with_nothing_delivered_the_fold_reaches_chime() {
    assert!(chime_pinged(&Default::default()));
}

#[test]
fn a_pair_the_fold_reaches_through_a_fresh_step_is_delivered_though_the_dispatch_delivered_it() {
    let already = std::iter::once(("Chime".to_string(), "PING".to_string())).collect();
    assert!(chime_pinged(&already));
}

#[test]
fn control_an_echo_of_an_emit_the_client_already_ran_is_not_folded_again() {
    let already = std::iter::once(("Source".to_string(), "X".to_string())).collect();
    assert!(!chime_pinged(&already));
}

#[test]
fn the_folded_delivery_sees_the_server_emit_as_event() {
    let outcomes = relay_chain()
        .program_turn().apply_server_response(&x_from_source(), &Default::default())
        .unwrap();
    let ring = outcomes
        .iter()
        .filter(|(t, _)| t == "Relay")
        .flat_map(|(_, r)| r.effect_results.iter())
        .find_map(|er| match &er.effect {
            orbital_core_base::effect_types::Effect::Emit { event, payload } if event == "RING" => {
                Some(serde_json::to_value(payload).unwrap())
            }
            _ => None,
        })
        .expect("Relay emits RING");
    assert_eq!(ring, json!({ "heardFrom": "Source", "heardEvent": "X" }));
}

/// Twin of `almadar-runtime/test/cascade-visit-key.test.ts` (one budget per dispatch): a trait's own
/// follow-up steps draw from `CROSS_TRAIT_CASCADE_CAP` like every other step; no per-trait cap below it.
fn self_looper(guarded: bool) -> std::sync::Arc<RuntimeKernel> {
    let mut arm = json!({
        "from": "running", "to": "running", "event": "TICK",
        "effects": [["set", "@entity.n", ["+", "@entity.n", 1]], ["emit", "TICK"]]
    });
    if guarded {
        arm["guard"] = json!(["<", "@entity.n", 30]);
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [
                { "name": "id", "type": "string" },
                { "name": "n", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Looper",
                "stateMachine": { "states": [{ "name": "running", "isInitial": true }], "transitions": [arm] }
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn looper_steps(kernel: &RuntimeKernel) -> usize {
    crate::support::door::run(
            &kernel.program_turn(),
            "Looper",
            None,
            "TICK",
            from_json_value(&json!({})).unwrap(),
        )
        .unwrap()
        .iter()
        .filter(|(t, r)| t == "Looper" && r.executed)
        .count()
}

#[test]
fn a_traits_own_thirty_step_loop_runs_to_the_end() {
    assert_eq!(looper_steps(&self_looper(true)), 30);
}

#[test]
fn a_traits_own_endless_loop_stops_at_the_dispatch_budget() {
    // The requested step plus the dispatch's CROSS_TRAIT_CASCADE_CAP follow-ups (JS twin pins 2001).
    assert_eq!(
        looper_steps(&self_looper(false)),
        CROSS_TRAIT_CASCADE_CAP + 1
    );
}

/// JS twin: "edge: a trait's own endless loop stops at the dispatch budget and says so".
#[test]
fn a_traits_own_endless_loop_names_itself_as_truncated() {
    let kernel = self_looper(false);
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Looper", None, "TICK", from_json_value(&json!({})).unwrap())
        .unwrap();
    let response = EventResponse::from_process_results(&outcomes, "Looper", "TICK");
    assert_eq!(response.cascade_truncated, Some(vec!["Looper".to_string()]));
    let bounded = self_looper(true);
    let outcomes = crate::support::door::run(&bounded.program_turn(), "Looper", None, "TICK", from_json_value(&json!({})).unwrap())
        .unwrap();
    assert_eq!(EventResponse::from_process_results(&outcomes, "Looper", "TICK").cascade_truncated, None);
}

/// L20: the serialized response of a two-hop cascade with sets and a render stays byte-identical across the entity-sharing change.
/// The row is only the fields the dispatch wrote (EXEC-DIST-7), in first-write order; the unwritten `title` default is not echoed.
#[test]
fn a_two_hop_cascade_response_serializes_byte_identically() {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "title", "type": "string", "default": "t" },
                { "name": "tags", "type": "array", "items": { "type": "string" }, "default": ["a"] },
                { "name": "hits", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Hop", "linkedEntity": "Note",
                "listens": [{ "event": "HOP_NEXT", "triggers": "HOP", "source": { "kind": "trait", "trait": "Hop" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "HOP",
                        "guard": [">", "@payload.left", 0],
                        "effects": [
                            ["set", "@entity.hits", ["+", "@entity.hits", 1]],
                            ["set", "@entity.tags", ["array/append", "@entity.tags", "b"]],
                            ["render-ui", "main", { "type": "typography", "content": "@entity.title" }],
                            ["emit", "HOP_NEXT", { "left": ["-", "@payload.left", 1] }]
                        ] }]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        crate::support::config(),
    );
    kernel.register_schema(schema).unwrap();
    let payload: Value = from_json_value(&json!({ "left": 2 })).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Hop",None, "HOP", payload).unwrap();
    let mut response = EventResponse::from_process_results(&outcomes, "Hop", "HOP");
    kernel.program_turn().seal_outcomes(&mut response, &outcomes, None, false);
    let bytes = serde_json::to_string(&response).unwrap();
    println!("TWO_HOP_RESPONSE {bytes}");
    assert_eq!(bytes, TWO_HOP_RESPONSE);
}

// EXEC-IDENTITY-4: the first frame sent to a session carries its identity (anonymous is `{}`), and its theme (G-CROSS-395).
const TWO_HOP_RESPONSE: &str = r#"{"success":true,"transitioned":true,"states":{"Hop":"idle"},"emittedEvents":[{"event":"HOP_NEXT","payload":{"left":1},"source":{"orbital":"Main","trait":"Hop","dispatched":true}},{"event":"HOP_NEXT","payload":{"left":0},"source":{"orbital":"Main","trait":"Hop","dispatched":true}}],"frames":{"session":"$program","from":0,"to":1,"ops":[["clear"],["put","Hop",{"hits":2,"tags":["a","b","b"]}]],"identity":{}},"clientEffectsByTrait":[{"traitName":"Hop","effect":["render-ui","main",{"type":"typography","content":"t"}],"event":"HOP","fromState":"idle"},{"traitName":"Hop","effect":["render-ui","main",{"type":"typography","content":"t"}],"event":"HOP","fromState":"idle"},{"traitName":"Hop","effect":["render-ui","main",{"type":"typography","content":"t"}]}],"effectResults":[{"effect":"set","action":"@entity.hits","success":true},{"effect":"set","action":"@entity.tags","success":true},{"effect":"emit","success":true,"target":"HOP_NEXT"},{"effect":"set","action":"@entity.hits","success":true},{"effect":"set","action":"@entity.tags","success":true},{"effect":"emit","success":true,"target":"HOP_NEXT"}]}"#;

/// EXEC-QUEUE-4: the step cap counts one settle pass. `Passer` runs two interleaved chains per pass (the worklist holds
/// two deliveries) and the second chain ends by starting the next pass alone; `bounded` ends each chain at `length`.
fn passer(bounded: bool) -> std::sync::Arc<RuntimeKernel> {
    let ends = |chain: &str| -> Json {
        if bounded {
            json!([{ "from": "run", "to": "run", "event": chain, "guard": ["<", "@payload.i", 400],
                     "effects": [["emit", format!("WORK_{chain}"), { "pass": "@payload.pass", "i": ["+", "@payload.i", 1] }]] }])
        } else {
            json!([{ "from": "run", "to": "run", "event": chain,
                     "effects": [["emit", format!("WORK_{chain}"), { "pass": "@payload.pass", "i": ["+", "@payload.i", 1] }]] }])
        }
    };
    let mut transitions = vec![json!({ "from": "run", "to": "run", "event": "ROUND", "guard": [">", "@payload.pass", 0],
        "effects": [["emit", "WORK_A", { "pass": "@payload.pass", "i": 0 }], ["emit", "WORK_B", { "pass": "@payload.pass", "i": 0 }]] })];
    transitions.extend(ends("A").as_array().unwrap().clone());
    transitions.extend(ends("B").as_array().unwrap().clone());
    transitions.push(json!({ "from": "run", "to": "run", "event": "B", "guard": [">=", "@payload.i", 400],
        "effects": [["emit", "ROUND_NEXT", { "pass": ["-", "@payload.pass", 1] }]] }));
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Passer",
                "listens": [
                    { "event": "WORK_A", "triggers": "A", "source": { "kind": "trait", "trait": "Passer" } },
                    { "event": "WORK_B", "triggers": "B", "source": { "kind": "trait", "trait": "Passer" } },
                    { "event": "ROUND_NEXT", "triggers": "ROUND", "source": { "kind": "trait", "trait": "Passer" } }
                ],
                "stateMachine": { "states": [{ "name": "run", "isInitial": true }], "transitions": transitions }
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn passer_run(kernel: &RuntimeKernel, passes: u64) -> (usize, bool) {
    let payload: Value = from_json_value(&json!({ "pass": passes })).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Passer",None, "ROUND", payload).unwrap();
    let steps = outcomes.iter().filter(|(t, r)| t == "Passer" && r.executed).count();
    (steps, outcomes.iter().any(|(_, r)| r.cascade_cut.is_some()))
}

#[test]
fn a_dispatch_of_many_settle_passes_runs_past_the_cap_in_total() {
    let (steps, cut) = passer_run(&passer(true), 5);
    assert!(steps > CROSS_TRAIT_CASCADE_CAP, "five passes of about 800 steps each: {steps}");
    assert!(!cut, "each pass is under the cap");
}

#[test]
fn control_a_pass_that_never_drains_is_still_cut_at_the_cap() {
    let (_, cut) = passer_run(&passer(false), 5);
    assert!(cut, "two chains that never end keep the worklist from draining");
}

#[test]
fn control_one_pass_under_the_cap_is_not_cut() {
    let (steps, cut) = passer_run(&passer(true), 1);
    assert!(steps > 400 && steps < CROSS_TRAIT_CASCADE_CAP && !cut, "{steps} {cut}");
}

#[test]
fn a_fan_out_runaway_that_drains_every_pass_is_cut_at_the_dispatch_total() {
    let kernel = passer(true);
    let payload: Value = from_json_value(&json!({ "pass": 100_000 })).unwrap();
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Passer",None, "ROUND", payload).unwrap();
    let steps = outcomes.iter().filter(|(t, r)| t == "Passer" && r.executed).count();
    let cut = outcomes.iter().find_map(|(_, r)| r.cascade_cut.as_ref()).expect("the dispatch is cut");
    assert_eq!(cut.cap, CROSS_TRAIT_DISPATCH_CAP);
    assert!(steps > CROSS_TRAIT_DISPATCH_CAP * 9 / 10 && steps <= CROSS_TRAIT_DISPATCH_CAP + 1, "{steps}");
}

#[test]
fn control_a_dispatch_of_many_passes_under_the_total_is_not_cut() {
    let (steps, cut) = passer_run(&passer(true), 50);
    assert!(steps > CROSS_TRAIT_CASCADE_CAP && steps < CROSS_TRAIT_DISPATCH_CAP && !cut, "{steps} {cut}");
}

/// G-CROSS-569: `Caller` asks `Store`, `Store` answers, and `Caller`'s continuation asks `Store` again in the same dispatch.
fn ask_twice(second_doc: &str) -> usize {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Caller",
                  "listens": [{ "event": "ANSWER", "triggers": "GOT", "source": { "kind": "trait", "trait": "Store" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "asking", "event": "GO", "effects": [["emit", "ASK", { "doc": "d" }]] },
                        { "from": "asking", "to": "done", "event": "GOT", "effects": [["emit", "ASK", { "doc": second_doc }]] }
                    ] } },
                { "name": "Store",
                  "listens": [{ "event": "ASK", "triggers": "LOOKUP", "source": { "kind": "trait", "trait": "Caller" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "LOOKUP", "effects": [["emit", "ANSWER", {}]] }] } }
            ]
        }]
    }))
    .unwrap();
    let kernel = crate::support::TestKernel::server().register(schema);
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Caller",None, "GO", Value::Null).unwrap();
    outcomes.iter().filter(|(t, r)| t == "Store" && r.executed).count()
}

#[test]
fn a_second_identical_ask_from_a_continuation_is_answered() {
    assert_eq!(ask_twice("d"), 2, "the second ask is a message of its own, though its payload repeats the first");
}

#[test]
fn control_a_second_ask_with_another_payload_is_delivered() {
    assert_eq!(ask_twice("e"), 2);
}

/// `Caller` emits one `PING` on `GO`; `leaves` traits hear it and run a step that enqueues nothing.
fn wide_fan(leaves: usize, leaf_effects: Json) -> std::sync::Arc<RuntimeKernel> {
    let mut traits = vec![json!({
        "name": "Caller",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "k": 1 }]] }]
        }
    })];
    for i in 0..leaves {
        traits.push(json!({
            "name": format!("Leaf{i}"),
            "listens": [{ "event": "PING", "triggers": "PING", "source": { "kind": "trait", "trait": "Caller" } }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": leaf_effects.clone() }]
            }
        }));
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number" }] },
            "traits": traits
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn wide_fan_run(kernel: &RuntimeKernel) -> (usize, EventResponse) {
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Caller",None, "GO", Value::Null).unwrap();
    let leaves = outcomes.iter().filter(|(t, r)| t.starts_with("Leaf") && r.executed).count();
    (leaves, EventResponse::from_process_results(&outcomes, "Caller", "GO"))
}

/// EXEC-QUEUE-4: the settle-pass cap bounds steps that extend the cascade. One emit heard by more listeners than the
/// cap, each running a step that enqueues nothing, delivers to every listener.
#[test]
fn a_fan_out_of_leaf_steps_wider_than_the_cap_reaches_every_listener() {
    let leaves = CROSS_TRAIT_CASCADE_CAP + 300;
    let (ran, response) = wide_fan_run(&wide_fan(leaves, json!([])));
    assert_eq!(ran, leaves);
    assert_eq!(response.rejections, None);
    assert_eq!(response.cascade_truncated, None);
}

/// A leaf that writes its own row still enqueues nothing: it is a leaf too.
#[test]
fn a_fan_out_of_writing_leaf_steps_wider_than_the_cap_reaches_every_listener() {
    let leaves = CROSS_TRAIT_CASCADE_CAP + 300;
    let (ran, response) = wide_fan_run(&wide_fan(leaves, json!([["set", "@entity.seen", 1]])));
    assert_eq!(ran, leaves);
    assert_eq!(response.rejections, None);
}

