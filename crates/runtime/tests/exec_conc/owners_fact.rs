//! P-057 Phase 4: the owners fact. Each trait's state has one owner class (a viewer's session, the program's shared
//! instance, or a keyed row), and a `listens` edge between owners is a message; the fact is static, read once from
//! the registered program.

use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use serde_json::{json, Value as Json};

fn program() -> OrbitalSchema {
    let sm = |event: &str| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": event }] });
    from_json_value(&json!({ "name": "owners", "typeContractVersion": 1, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "emits": [{ "event": "ASK", "scope": "external" }],
              "listens": [{ "event": "TOLD", "triggers": "TOLD", "source": { "kind": "trait", "trait": "Desk" } },
                          { "event": "SEEN", "triggers": "SEEN", "source": { "kind": "trait", "trait": "Pane" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "TOLD" }, { "from": "idle", "to": "idle", "event": "SEEN" }] } },
            { "name": "Pane", "linkedEntity": "Cart", "emits": [{ "event": "SEEN", "scope": "external" }], "stateMachine": sm("GO") },
            { "name": "Desk", "linkedEntity": "Cart",
              "emits": [{ "event": "TOLD", "scope": "external" }, { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "listens": [{ "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": "View" } }],
              "stateMachine": sm("ASK") },
            { "name": "Line", "linkedEntity": "Cart",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": sm("WORK") }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }, { "ref": "Pane" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn fact() -> Json {
    let kernel = crate::support::TestKernel::server().register(program());
    value_to_json(&kernel.owners_fact())
}

fn edge<'a>(fact: &'a Json, from: &str, to: &str) -> &'a Json {
    fact["edges"].as_array().unwrap().iter().find(|e| e["from"] == from && e["to"] == to).unwrap_or_else(|| panic!("no edge {from} -> {to}: {fact}"))
}

#[test]
fn each_trait_has_one_owner_class() {
    let fact = fact();
    let owner = |name: &str| fact["traits"].as_array().unwrap().iter().find(|t| t["trait"] == name).unwrap()["owner"].clone();
    assert_eq!(owner("View"), "session");
    assert_eq!(owner("Pane"), "session");
    assert_eq!(owner("Desk"), "shared", "a boot trait is the program's one instance");
    assert_eq!(owner("Line"), "row", "a keyed trait is an owner per row");
}

#[test]
fn an_edge_between_owners_is_crossing_and_one_inside_a_session_is_not() {
    let fact = fact();
    assert_eq!(edge(&fact, "View", "Desk")["crossing"], true, "session to shared");
    assert_eq!(edge(&fact, "Desk", "View")["crossing"], true, "shared to session");
    assert_eq!(edge(&fact, "Desk", "Line")["crossing"], true, "to a row");
    assert_eq!(edge(&fact, "Desk", "Line")["keyed"], true);
    assert_eq!(edge(&fact, "Pane", "View")["crossing"], false, "control: two traits of one session");
}

/// `View` (a session's) asks `Desk` (shared), which sends `WORK` to the row `r1` of `Line` and answers `TOLD` back.
fn cascade_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "cascade", "typeContractVersion": 1, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "emits": [{ "event": "ASK", "scope": "external" }],
              "listens": [{ "event": "TOLD", "triggers": "TOLD", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ASK", {}]] }, { "from": "idle", "to": "idle", "event": "TOLD" }] } },
            { "name": "Desk", "linkedEntity": "Cart",
              "emits": [{ "event": "TOLD", "scope": "external" }, { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "listens": [{ "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "WORK", { "key": "r1" }], ["emit", "TOLD", {}]] }] } },
            { "name": "Line", "linkedEntity": "Cart",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "WORK" }] } }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// Each outcome of a dispatch reports its owner class and whether it ran on an owner other than the dispatch's first
/// step's, as both kernels report them (EXEC-CONC-10).
#[test]
fn each_outcome_reports_its_owner_and_whether_it_crossed() {
    let kernel = crate::support::TestKernel::server().register(cascade_program());
    let _viewer = kernel.enter_session("s1");
    let outcomes = kernel.dispatch("View", None, "GO", from_json_value(&json!({})).unwrap()).unwrap();
    let owners = kernel.outcome_owners(&outcomes);
    let seen: Vec<(String, String, &str, bool)> = outcomes
        .iter()
        .zip(owners.iter())
        .filter(|((_, r), _)| r.executed)
        .map(|((t, r), (class, crossing))| (t.clone(), r.event.clone().unwrap_or_default(), *class, *crossing))
        .collect();
    let of = |t: &str, e: &str| seen.iter().find(|(tt, ee, _, _)| tt == t && ee == e).map(|(_, _, c, x)| (*c, *x)).unwrap_or_else(|| panic!("no {t}.{e} in {seen:?}"));
    assert_eq!(of("View", "GO"), ("session", false), "the first step is the dispatch's own owner");
    assert_eq!(of("Desk", "ASK"), ("shared", true), "the shared trait is another owner");
    assert_eq!(of("Line", "WORK"), ("row", true), "a row is an owner of its own");
    assert_eq!(of("View", "TOLD"), ("session", false), "control: back on the session's own owner");
}
