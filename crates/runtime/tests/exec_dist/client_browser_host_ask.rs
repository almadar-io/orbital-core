//! A browser kernel's `browser/page-facts` and `os/fetch` are its host's (the page, the browser's fetch): handed to it
//! as a `host-ask` with their completion, as `kv/` is. The kernel still checks what it owns first (the fact names; the
//! egress origin), and a refused call fails on its route without asking.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use serde_json::json;

const COLLECTOR: &str = "https://collector.example.test";

fn program(effect: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "egress": [COLLECTOR],
        "orbitals": [{ "name": "Page",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Reporter", "linkedEntity": "Run", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [effect] },
                    { "from": "idle", "to": "idle", "event": "DONE" },
                    { "from": "idle", "to": "idle", "event": "FAILED" }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Reporter" }] }] }]
    }))
    .unwrap()
}

fn run(effect: serde_json::Value) -> serde_json::Value {
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(program(effect), "c1", crate::support::SCHEDULER).unwrap();
    let wire = k.dispatch("Reporter", None, "INIT", Value::Null).unwrap();
    serde_json::to_value(&wire.response).unwrap()
}

fn host_asks(response: &serde_json::Value) -> Vec<serde_json::Value> {
    response["clientEffectsByTrait"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["effect"][0] == "host-ask")
        .map(|e| e["effect"].clone())
        .collect()
}

fn failed(response: &serde_json::Value) -> Option<serde_json::Value> {
    response["emittedEvents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["event"] == "FAILED")
        .cloned()
}

#[test]
fn a_browser_kernel_hands_page_facts_to_its_host_with_the_fields_and_routes() {
    let response = run(
        json!(["browser/page-facts", ["hostname", "referrer", "screenWidth"], { "emit": { "success": "DONE", "failure": "FAILED" } }]),
    );
    let asks = host_asks(&response);
    assert_eq!(asks.len(), 1, "{response}");
    assert_eq!(asks[0][1], "browser/page-facts");
    assert_eq!(
        asks[0][2],
        json!([["hostname", "referrer", "screenWidth"]]),
        "{response}"
    );
    assert_eq!(asks[0][3]["success"], "DONE", "{response}");
    assert_eq!(asks[0][3]["failure"], "FAILED", "{response}");
    assert!(failed(&response).is_none(), "{response}");
}

#[test]
fn control_page_facts_naming_an_unknown_fact_fails_on_its_route_and_is_never_asked() {
    let response = run(
        json!(["browser/page-facts", ["cookie"], { "emit": { "success": "DONE", "failure": "FAILED" } }]),
    );
    assert!(host_asks(&response).is_empty(), "{response}");
    let failure = failed(&response).expect("the failure route");
    assert!(
        failure["payload"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("cookie"),
        "{failure}"
    );
}

#[test]
fn a_browser_kernel_hands_a_fetch_to_a_declared_origin_to_its_host() {
    let url = format!("{COLLECTOR}/e");
    let response = run(
        json!(["os/fetch", "POST", url, { "headers": [], "body": "", "timeoutMs": 1000 }, { "emit": { "success": "DONE", "failure": "FAILED" } }]),
    );
    let asks = host_asks(&response);
    assert_eq!(asks.len(), 1, "{response}");
    assert_eq!(asks[0][1], "os/fetch");
    assert_eq!(asks[0][2][1], json!(url), "{response}");
    assert_eq!(asks[0][3]["success"], "DONE", "{response}");
    assert!(failed(&response).is_none(), "{response}");
}

#[test]
fn control_a_fetch_to_an_undeclared_origin_is_refused_by_the_kernel_never_asked() {
    let response = run(
        json!(["os/fetch", "POST", "https://elsewhere.example.test/e", { "headers": [], "body": "", "timeoutMs": 1000 }, { "emit": { "success": "DONE", "failure": "FAILED" } }]),
    );
    assert!(host_asks(&response).is_empty(), "{response}");
    let failure = failed(&response).expect("the failure route");
    assert!(
        failure["payload"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("egress"),
        "{failure}"
    );
}

#[test]
fn control_a_streamed_fetch_on_a_browser_kernel_fails_by_name_never_asked() {
    let url = format!("{COLLECTOR}/e");
    let response = run(
        json!(["os/fetch", "GET", url, { "headers": [], "stream": true }, { "emit": { "success": "DONE", "failure": "FAILED" } }]),
    );
    assert!(host_asks(&response).is_empty(), "{response}");
    let failure = failed(&response).expect("the failure route");
    assert!(
        failure["payload"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("stream"),
        "{failure}"
    );
}

#[test]
fn a_beacon_to_an_undeclared_origin_is_refused_by_the_kernel_denied_never_asked() {
    let response = run(json!(["browser/beacon", "https://elsewhere.example.test/e", { "text": "hit" }, { "emit": { "success": "DONE", "failure": "FAILED" } }]));
    assert!(host_asks(&response).is_empty(), "{response}");
    let failure = failed(&response).expect("the failure route");
    assert!(failure["payload"]["error"].as_str().unwrap_or_default().contains("egress"), "{failure}");
    assert_eq!(failure["payload"]["kind"], "denied", "{failure}");
}

#[test]
fn control_a_beacon_to_a_declared_origin_is_handed_to_the_host_with_its_url_and_request() {
    let url = format!("{COLLECTOR}/e");
    let response = run(json!(["browser/beacon", url, { "text": "hit" }, { "emit": { "success": "DONE", "failure": "FAILED" } }]));
    let asks = host_asks(&response);
    assert_eq!(asks.len(), 1, "{response}");
    assert_eq!(asks[0][1], "browser/beacon");
    assert_eq!(asks[0][2], json!([url, { "text": "hit" }]), "{response}");
    assert!(failed(&response).is_none(), "{response}");
}
