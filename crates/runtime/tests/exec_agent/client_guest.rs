// A client-role guest (`program/open { role: "client", topology }`) is the kernel a browser host embeds: each dispatch
// answers the legs `EmbeddedKernel` plans and `HostTopology` selects (EXEC-DIST-2, -11). `kernel/step { facts: true }`
// also answers what the leg planner decides from, as the kernel computed it (EXEC-DIST-2, -6).

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::client::bridge::HostTopology;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::EmbeddedKernel;
use orbital_core_runtime::entity_source::InMemoryEntityCache;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn emit() -> Json {
    json!({ "success": "ANSWERED", "failure": "REFUSED" })
}

/// An opener whose `OPEN` opens `@payload.program` with `@payload.options`, `DISPATCH` dispatches `@payload.address`
/// into it, `MOUNT` mounts `@payload.mount` in it, and `STEP` runs `kernel/step` with `@payload.request`; `got` keeps
/// each answer. A completion's `emit` is read from the options as written, so each options record is a literal.
fn opener() -> Arc<RuntimeKernel> {
    let program = json!({
        "name": "Playground",
        "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener",
                "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [
                        ["program/open", "@payload.program", "@payload.options", { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"], ["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "DISPATCH", "effects": [
                        ["program/dispatch", "@payload.address", "@payload.payload", { "guest": "@entity.guest", "emit": emit() }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "MOUNT", "effects": [
                        ["program/dispatch", "", {}, { "guest": "@entity.guest", "mount": "@payload.mount", "emit": emit() }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.got", ["kernel/step", "@entity.guest", "@payload.request"]]] },
                    { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"], ["set", "@entity.refused", null]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                ] }
            }]
        }]
    });
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(from_json_value::<OrbitalSchema>(&program).unwrap()).unwrap();
    kernel
}

fn send(kernel: &RuntimeKernel, event: &str, payload: Json) -> Json {
    crate::support::door::run(&kernel.program_turn(), "Opener", None, event, from_json_value::<Value>(&payload).unwrap()).unwrap();
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap()
}

fn opened(program: &Json, options: Json) -> std::sync::Arc<RuntimeKernel> {
    let kernel = opener();
    let after = send(&kernel, "OPEN", json!({ "program": program, "options": options }));
    assert!(after["guest"].is_string(), "the guest opened: {after}");
    kernel
}

fn cases() -> Vec<Json> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/exec_dist/client_legs/cases.json");
    serde_json::from_str::<Json>(&std::fs::read_to_string(path).unwrap()).unwrap()["cases"].as_array().unwrap().clone()
}

fn leg(kind: &str, orbital: &str, request: &impl serde::Serialize) -> Json {
    json!({ "kind": kind, "orbital": orbital, "request": serde_json::to_value(request).unwrap() })
}

/// What the web host posts for one dispatch of `embedded` to a host of `topology` (`planDispatch`, `sendLegs`).
fn embedded_dispatch(embedded: &EmbeddedKernel, topology: HostTopology, trait_name: &str, event: &str, payload: Value) -> Vec<Json> {
    let wire = embedded.dispatch(trait_name, None, event, payload).unwrap();
    let kind = if wire.server_legs.is_empty() { "stateful" } else { "leg" };
    topology
        .dispatch_legs(&wire)
        .legs
        .into_iter()
        .map(|planned| {
            let leg_request = std::sync::Arc::unwrap_or_clone(planned.leg);
            let request = if planned.keeps_state { leg_request } else { embedded.stateful_leg(leg_request) };
            leg(kind, &planned.orbital, &request)
        })
        .collect()
}

/// What the web host posts for one mount batch of `embedded` to a host of `topology` (`settleMount`).
fn embedded_mount(embedded: &EmbeddedKernel, topology: HostTopology, seeds: &[MountSeed]) -> Vec<Json> {
    let wire = embedded.dispatch_route_mount(None, seeds, None, Value::Null).unwrap();
    let mut legs = Vec::new();
    for group in topology.mount_legs(wire.legs.clone(), wire.stateful_legs.clone()) {
        legs.push(leg("leg", &group.orbital, &group.leg));
    }
    for hop in &wire.hops {
        legs.push(leg("hop", &hop.orbital, &hop.leg));
    }
    legs
}

#[test]
fn a_client_role_guest_plans_the_legs_the_embedded_kernel_plans_for_the_client_leg_cases() {
    let mut compared = 0;
    for case in cases() {
        let steps = case["steps"].as_array().unwrap();
        // A step the host runs and the client folds, or one pushed to it, is a fold: the guest plans no fold yet.
        if steps.iter().any(|s| s.get("push").is_some() || s["fold"] == true) {
            continue;
        }
        for (topology, word) in [(HostTopology::CarriesCircuitState, "carries"), (HostTopology::HoldsCircuitState, "holds")] {
            let program = &case["program"];
            let kernel = opened(program, json!({ "role": "client", "clientId": "client","topology": word, "mount": false }));
            let halves = orbital_core_runtime::config::ProgramHalves::Split;
            let embedded = EmbeddedKernel::with_halves(from_json_value::<OrbitalSchema>(program).unwrap(), "client", None, halves, crate::support::SCHEDULER).unwrap();
            for (at, step) in steps.iter().enumerate() {
                let (guest, native) = if let Some(mount) = step.get("mount") {
                    let seeds: Vec<MountSeed> = mount
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|t| MountSeed { r#trait: t.as_str().unwrap().to_string(), event: LifecycleEvent::Init })
                        .collect();
                    let asked = json!(seeds.iter().map(|s| json!({ "trait": s.r#trait, "event": "INIT" })).collect::<Vec<_>>());
                    let after = send(&kernel, "MOUNT", json!({ "mount": asked }));
                    (after, embedded_mount(&embedded, topology, &seeds))
                } else if let Some(dispatch) = step.get("dispatch") {
                    let (t, e) = (dispatch["trait"].as_str().unwrap(), dispatch["event"].as_str().unwrap());
                    let payload = dispatch.get("payload").cloned().unwrap_or(json!({}));
                    let after = send(&kernel, "DISPATCH", json!({ "address": format!("{t}.{e}"), "payload": payload }));
                    (after, embedded_dispatch(&embedded, topology, t, e, from_json_value(&payload).unwrap()))
                } else {
                    continue;
                };
                assert!(guest["refused"].is_null(), "{} step {at} on {word}: the guest refused: {guest}", case["name"]);
                assert_eq!(
                    guest["got"]["legs"],
                    json!(native),
                    "{} step {at} on {word}: the guest posts what the embedded kernel posts",
                    case["name"]
                );
                for (name, state) in guest["got"]["states"].as_object().unwrap() {
                    assert_eq!(
                        state.as_str(),
                        Some(embedded.kernel().program_turn().snapshot_trait(name, None).state.as_str()).filter(|s| !s.is_empty()).or(state.as_str()),
                        "{} step {at} on {word}: the guest reports {name} where the embedded kernel holds it",
                        case["name"]
                    );
                }
                let posts: Vec<Json> = native.iter().map(|l| json!([l["request"]["event"], l["request"]["targetTrait"]])).collect();
                for expect in case["expect"].as_array().unwrap().iter().filter(|x| x["step"] == at && x.get("posts").is_some()) {
                    let applies = expect["topology"] == "both"
                        || (expect["topology"] == "carrying" && word == "carries")
                        || (expect["topology"] == "stateful" && word == "holds");
                    if applies {
                        assert_eq!(json!(posts), expect["posts"], "{} step {at} on {word}: the case's own expectation", case["name"]);
                    }
                }
                compared += 1;
            }
        }
    }
    assert!(compared >= 16, "the dispatch and mount steps of the client leg cases were compared on both topologies: {compared}");
}

#[test]
fn control_a_server_role_guest_answers_no_legs() {
    let case = cases().into_iter().find(|c| c["name"] == "notes-listener-retarget").unwrap();
    let kernel = opened(&case["program"], json!({ "integrations": "live" }));
    let after = send(&kernel, "DISPATCH", json!({ "address": "Browse.EDIT_ROW", "payload": { "id": "n1" } }));
    assert!(after["refused"].is_null(), "the server-role guest ran it: {after}");
    assert!(after["got"].get("legs").is_none(), "a server-role guest runs its dispatch and posts nothing: {after}");
}

#[test]
fn a_client_role_guests_kernel_answers_that_it_is_a_guest_and_its_openers_does_not() {
    let case = cases().into_iter().find(|c| c["name"] == "notes-listener-retarget").unwrap();
    let kernel = opener();
    let after = send(&kernel, "OPEN", json!({ "program": case["program"], "options": { "role": "client", "clientId": "client","mount": false } }));
    let guest = kernel.guest_kernel(after["guest"].as_str().expect("the guest opened")).expect("the handle names a guest");
    assert!(guest.is_guest());
    assert!(!kernel.is_guest());
}

#[test]
fn edge_a_client_role_guest_is_opened_unmounted_and_names_its_topology() {
    let case = cases().into_iter().find(|c| c["name"] == "notes-listener-retarget").unwrap();
    let kernel = opener();
    let mounted = send(&kernel, "OPEN", json!({ "program": case["program"], "options": { "role": "client", "clientId": "client","mount": true } }));
    assert!(mounted["refused"]["error"].as_str().unwrap_or_default().contains("mount false"), "{mounted}");
    let topology = send(&kernel, "OPEN", json!({ "program": case["program"], "options": { "role": "client", "clientId": "client","mount": false, "topology": "stateless" } }));
    assert!(topology["refused"]["error"].as_str().unwrap_or_default().contains("`topology`"), "{topology}");
    let split = send(&kernel, "OPEN", json!({ "program": case["program"], "options": { "role": "client", "clientId": "client","mount": false, "split": true } }));
    assert!(split["refused"]["error"].as_str().unwrap_or_default().contains("`split`"), "{split}");
}

fn facts_program() -> Json {
    json!({
        "name": "Facts",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Item", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "items", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Draft", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "drafts", "browser": true, "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] }],
            "traits": [{
                "name": "Lister",
                "linkedEntity": "Item",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SAVE", "effects": [
                        ["persist", "create", "Item", { "title": "x" }],
                        ["render-ui", "main", { "type": "typography", "content": "saved" }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "DRAFT", "effects": [["persist", "create", "Draft", { "title": "x" }]] },
                    { "from": "idle", "to": "idle", "event": "MINE", "guard": ["=", "@user.id", "u1"], "effects": [] }
                ] }
            }]
        }]
    })
}

fn stepped(role: Json, event: &str, facts: bool) -> Json {
    let kernel = opened(&facts_program(), role);
    let mut request = json!({ "trait": "Lister", "from": "idle", "event": event, "payload": {}, "entity": {} });
    if facts {
        request["facts"] = json!(true);
    }
    send(&kernel, "STEP", json!({ "request": request }))["got"].clone()
}

#[test]
fn a_client_role_step_reports_a_server_effect_as_delegated_to_a_server_leg() {
    let got = stepped(json!({ "role": "client", "clientId": "client","mount": false }), "SAVE", true);
    let effects = got["effects"].as_array().unwrap();
    let persist = effects.iter().find(|e| e["type"] == "persist").unwrap_or_else(|| panic!("the persist is answered: {got}"));
    assert_eq!(persist["outcome"], "delegated", "{got}");
    assert_eq!(persist["residence"], "server", "{got}");
    assert_eq!(persist["browserRows"], false, "{got}");
    let paint = effects.iter().find(|e| e["type"] == "render-ui").unwrap();
    // No executor holds a render handler: a paint is the step's client effect, answered in `rendered`, never a leg.
    assert_eq!(paint["outcome"], "skipped", "{got}");
    assert!(paint.get("residence").is_none(), "{got}");
    assert_eq!(got["rendered"][0]["slot"], "main", "the paint stays in the browser: {got}");
    assert_eq!(got["owesHost"], true, "a delegated effect owes the host: {got}");
    assert_eq!((got["trait"].clone(), got["event"].clone(), got["emitter"].clone()), (json!("Lister"), json!("SAVE"), Json::Null), "{got}");
}

#[test]
fn a_client_role_step_reports_a_browser_stored_write_as_a_browser_leg() {
    let got = stepped(json!({ "role": "client", "clientId": "client","mount": false }), "DRAFT", true);
    let persist = got["effects"].as_array().unwrap().iter().find(|e| e["type"] == "persist").cloned().unwrap_or_else(|| panic!("{got}"));
    assert_eq!(persist["outcome"], "delegated", "{got}");
    assert_eq!(persist["residence"], "browser", "{got}");
    assert_eq!(persist["browserRows"], true, "{got}");
}

#[test]
fn control_a_server_role_step_runs_the_same_effect_and_owes_nothing() {
    let got = stepped(json!({ "integrations": "live" }), "SAVE", true);
    let persist = got["effects"].as_array().unwrap().iter().find(|e| e["type"] == "persist").cloned().unwrap_or_else(|| panic!("{got}"));
    assert_eq!(persist["outcome"], "ran", "{got}");
    assert!(persist.get("residence").is_none(), "only a delegated effect names where it runs: {got}");
    assert_eq!(got["owesHost"], false, "{got}");
}

#[test]
fn control_without_facts_a_step_answers_as_before() {
    let got = stepped(json!({ "role": "client", "clientId": "client","mount": false }), "SAVE", false);
    assert!(got["effects"].as_array().unwrap().iter().all(|e| e.get("outcome").is_none()), "{got}");
    assert!(got.get("owesHost").is_none() && got.get("entryBefore").is_none(), "{got}");
}

#[test]
fn a_step_whose_guard_reads_the_viewer_is_reported_viewer_guarded() {
    let got = stepped(json!({ "role": "client", "clientId": "client","mount": false }), "MINE", true);
    assert_eq!(got["viewerGuarded"], true, "only the host knows the viewer (EXEC-DIST-2b): {got}");
}

#[test]
fn control_a_step_with_no_viewer_guard_is_not_viewer_guarded() {
    let got = stepped(json!({ "role": "client", "clientId": "client","mount": false }), "SAVE", true);
    assert_eq!(got["viewerGuarded"], false, "{got}");
}

fn hashed_program(name: &str) -> (Json, String) {
    let program = json!({ "name": name, "typeContractVersion": 1, "orbitals": [{
        "name": "Home", "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [], "pages": [] }] });
    let digest = orbital_core_base::program_ref::ProgramDigest::of(&from_json_value::<OrbitalSchema>(&program).unwrap()).unwrap().to_hex();
    (program, digest)
}

#[test]
fn a_client_role_open_by_digest_boots_the_program_an_earlier_whole_open_held() {
    let (program, digest) = hashed_program("by-digest-held");
    opened(&program, json!({ "role": "client", "clientId": "client","mount": false }));
    let kernel = opener();
    let after = send(&kernel, "OPEN", json!({ "program": { "digest": digest }, "options": { "role": "client", "clientId": "client","mount": false } }));
    assert!(after["guest"].is_string(), "the held program opened by its hash: {after}");
}

#[test]
fn edge_a_client_role_open_by_an_unheld_digest_is_refused_program_not_held() {
    let (_, digest) = hashed_program("by-digest-never-opened");
    let kernel = opener();
    send(&kernel, "OPEN", json!({ "program": { "digest": digest }, "options": { "role": "client", "clientId": "client","mount": false } }));
    let refused = serde_json::to_string(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(refused.contains("program-not-held"), "the opener is told to send it whole: {refused}");
}

#[test]
fn control_a_whole_client_role_open_still_boots() {
    let (program, _) = hashed_program("by-digest-control");
    opened(&program, json!({ "role": "client", "clientId": "client","mount": false }));
}
