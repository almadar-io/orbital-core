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

/// `stepOwner` says who a step runs as, a `per` listen which process holds the instance (EXEC-OWNER-1): a keyed trait
/// that states the program is still its row's.
#[test]
fn a_keyed_trait_that_states_the_program_is_still_its_rows() {
    let stating = |owner: Option<&str>| {
        let mut schema = serde_json::to_value(program()).unwrap();
        if let Some(owner) = owner {
            schema["orbitals"][0]["traits"][3]["config"] = json!({ "stepOwner": { "type": "string", "default": owner } });
        }
        let fact = value_to_json(&crate::support::TestKernel::server().register(from_json_value(&schema).unwrap()).owners_fact());
        let line = fact["traits"].as_array().unwrap().iter().find(|t| t["trait"] == "Line").unwrap().clone();
        (line["owner"].clone(), line["declaredProgram"].clone())
    };
    assert_eq!(stating(Some("program")), (json!("row"), json!(true)));
    assert_eq!(stating(None), (json!("row"), json!(false)), "control: a keyed trait that states nothing");
    assert_eq!(stating(Some("viewer")).0, json!("session"), "control: a stated viewer keeps the session's instance");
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
    let turn = kernel.host_turn(Some("s1"));
    let outcomes = crate::support::door::run(&turn, "View", None, "GO", from_json_value(&json!({})).unwrap()).unwrap();
    let owners = kernel.outcome_owners(&outcomes);
    let seen: Vec<(String, String, &str, bool)> = outcomes
        .iter()
        .zip(owners.iter())
        .filter(|((_, r), _)| r.executed)
        .map(|((t, r), step)| (t.clone(), r.event.clone().unwrap_or_default(), step.owner.as_str(), step.crossing))
        .collect();
    let of = |t: &str, e: &str| seen.iter().find(|(tt, ee, _, _)| tt == t && ee == e).map(|(_, _, c, x)| (*c, *x)).unwrap_or_else(|| panic!("no {t}.{e} in {seen:?}"));
    assert_eq!(of("View", "GO"), ("session", false), "the first step is the dispatch's own owner");
    assert_eq!(of("Desk", "ASK"), ("shared", true), "the shared trait is another owner");
    assert_eq!(of("Line", "WORK"), ("row", true), "a row is an owner of its own");
    assert_eq!(of("View", "TOLD"), ("session", false), "control: back on the session's own owner");
}

/// The hops a response carries report the same owner and crossing as the dispatch's outcomes (P-058 W19b-4): every host
/// reads them off the wire instead of deciding them.
#[test]
fn each_hop_on_the_wire_carries_the_owner_and_crossing_of_its_outcome() {
    let kernel = crate::support::TestKernel::server().register(cascade_program());
    let turn = kernel.host_turn(Some("s1"));
    let outcomes = crate::support::door::run(&turn, "View", None, "GO", from_json_value(&json!({})).unwrap()).unwrap();
    let mut response = orbital_core_runtime::effects::response::EventResponse::success("");
    kernel.stamp_hops(&mut response, &outcomes);
    let hops = response.transitions.expect("the dispatch ran steps");
    let of = |t: &str, e: &str| {
        hops.iter().find(|hop| hop.trait_name == t && hop.event.as_deref() == Some(e)).map(|hop| (hop.owner.as_str(), hop.crossing)).unwrap_or_else(|| panic!("no {t}.{e} in {hops:?}"))
    };
    assert_eq!(of("View", "GO"), ("session", false));
    assert_eq!(of("Desk", "ASK"), ("shared", true));
    assert_eq!(of("Line", "WORK"), ("row", true));
    assert_eq!(of("View", "TOLD"), ("session", false), "control: back on the session's own owner");
}

fn painting_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "pages", "typeContractVersion": 1, "orbitals": [{
        "name": "Home",
        "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "boolean" }] },
        "traits": [{ "name": "Page", "linkedEntity": "View",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": [
                { "from": "idle", "to": "shown", "event": "INIT", "effects": [["set", "@entity.seen", true], ["render-ui", "main", { "type": "stack", "children": [] }]] }] } }],
        "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }] }] }] }))
    .unwrap()
}

fn table_entries(tables: &Json, table: &str) -> u64 {
    tables.as_array().unwrap().iter().find(|t| t["table"] == table).unwrap_or_else(|| panic!("no table {table}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// `program/inputs { turns }`'s `tables` counts what each kernel table holds: a session that painted a page holds a
/// render and a frame.
#[test]
fn a_painted_page_shows_in_the_render_and_frame_tables() {
    let kernel = crate::support::TestKernel::server().register(painting_program());
    {
        let turn = kernel.host_turn(Some("ana"));
        crate::support::door::run(&turn, "Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    }
    let tables = value_to_json(&kernel.tables_fact());
    assert!(table_entries(&tables, "renders") > 0, "the painted instance is not counted: {tables}");
    assert!(table_entries(&tables, "frames") > 0, "the written frame is not counted: {tables}");
    for table in ["renderMaps", "states", "deferredAsks", "sessions", "endedSessions", "mailboxes"] {
        table_entries(&tables, table);
    }
    for table in [
        "sessionLives", "leftWaiting", "themes", "locales", "pages",
        "viewRecords", "viewRecordFrames", "viewRecordBytes", "scratchSessions", "inboundViews", "mountClients", "mountedTraits",
        "deadlinesFired", "deadlineInstantsFailed", "keyedParks", "sharedReads", "deliveriesSeen", "storeAskFrames", "retiredStoreAsks", "storeSeeds",
        "carriedRows", "composedCallsite", "composedCallsiteBytes", "repaintSeen", "removedRows", "captureChildren", "guests",
        "replyWaiters", "renderSlots", "renderHostPaints", "renderRowsWritten", "memEntries", "gpuEntries", "lazyPending",
        "rows", "mountHeld", "mountAwaiting", "programInbox", "askerInbox", "settledRows", "renderScopes",
        "stepCosts", "dispatchPeaks", "storeCallsOldestMs",
    ] {
        table_entries(&tables, table);
    }
    assert!(table_entries(&tables, "renderSlots") > 0, "the painted slot is not counted: {tables}");
    #[cfg(feature = "wire-drivers")]
    for table in ["tlsSockets", "tlsPending", "tlsParks", "tlsTombstones", "plainSocketHolds"] {
        table_entries(&tables, table);
    }
}

/// C4: who a unit steps for travels in its context, so no table keyed by thread exists: a dispatch on a thread that never
/// entered a session counts no session, asker, seam or run-identity thread.
#[test]
fn a_dispatch_on_a_thread_that_never_entered_a_session_leaves_no_thread_table() {
    let kernel = crate::support::TestKernel::server().register(painting_program());
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Page" && r.executed), "control: the dispatch ran its step");
    let tables = value_to_json(&kernel.tables_fact());
    for gone in ["sessionThreads", "askerThreads", "seamThreads", "runIdentities"] {
        assert!(tables.as_array().unwrap().iter().all(|t| t["table"] != gone), "{gone} is still a table: {tables}");
    }
}

#[test]
fn control_a_fresh_kernel_holds_no_render_or_frame() {
    let kernel = crate::support::TestKernel::server().register(painting_program());
    let tables = value_to_json(&kernel.tables_fact());
    assert_eq!(table_entries(&tables, "renders"), 0, "{tables}");
    assert_eq!(table_entries(&tables, "frames"), 0, "{tables}");
    assert_eq!(table_entries(&tables, "renderSlots"), 0, "{tables}");
    assert_eq!(table_entries(&tables, "mailboxes"), 0, "no owner pool exists: {tables}");
}
