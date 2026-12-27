// P-058 owner ruling 2026-12-01: `program/read { resolve, owners: true }` answers the owners fact (EXEC-CONC-10) of a
// program only registered in a kernel of its own. These pin what that read relies on: registering runs nothing of the
// program, and the fact is the one `program/inputs { owners: true }` answers on the same registration.

use crate::support::door;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::{ServiceCaller, ServiceHandler, SubstrateFailure, SubstrateHandler};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::{RecordedMessage, Schedule};
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use parking_lot::Mutex;
use serde_json::{json, Value as Json};
use std::sync::Arc;

#[derive(Default)]
struct Asked(Mutex<Vec<String>>);

impl SubstrateHandler for Asked {
    fn run(&self, op: &str, _args: &[Value]) -> Result<Value, SubstrateFailure> {
        self.0.lock().push(op.to_string());
        Ok(Value::Null)
    }
}

/// `View` and `Probe` are a session's, `Desk` a boot trait whose `INIT` emits and asks the host, `Line` a keyed row.
fn program() -> OrbitalSchema {
    let sm = |event: &str| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": event }] });
    from_json_value(&json!({ "name": "owners-read", "typeContractVersion": 1, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "emits": [{ "event": "ASK", "scope": "external" }],
              "stateMachine": sm("GO") },
            { "name": "Probe", "linkedEntity": "Cart",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/inputs", { "owners": true }, { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }] } },
            { "name": "Desk", "linkedEntity": "Cart",
              "emits": [{ "event": "BOOTED", "scope": "external" }, { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "listens": [{ "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "booted" }], "transitions": [
                  { "from": "idle", "to": "booted", "event": "INIT", "effects": [["emit", "BOOTED", {}], ["program/read", "app x [ version: \"1.0.0\" ]", {}, { "emit": { "success": "ASK", "failure": "ASK" } }]] },
                  { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "WORK", { "key": "r1" }]] }] } },
            { "name": "Line", "linkedEntity": "Cart",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": sm("WORK") }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }, { "ref": "Probe" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn registered(asked: &Arc<Asked>) -> Arc<RuntimeKernel> {
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.substrate_handler = Some(Arc::clone(asked) as Arc<dyn SubstrateHandler>);
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(program()).expect("the program registers");
    kernel
}

fn owner(fact: &Json, name: &str) -> Json {
    fact["traits"].as_array().unwrap().iter().find(|t| t["trait"] == name).unwrap_or_else(|| panic!("no trait {name}: {fact}"))["owner"].clone()
}

#[test]
fn a_registered_programs_owners_fact_names_a_session_trait_a_keyed_row_and_a_boot_trait() {
    let fact = value_to_json(&registered(&Arc::default()).owners_fact());
    assert_eq!(owner(&fact, "View"), "session");
    assert_eq!(owner(&fact, "Line"), "row");
    assert_eq!(owner(&fact, "Desk"), "shared");
    let edge = fact["edges"].as_array().unwrap().iter().find(|e| e["from"] == "Desk" && e["to"] == "Line").unwrap_or_else(|| panic!("no edge Desk -> Line: {fact}")).clone();
    assert_eq!((edge["event"].clone(), edge["triggers"].clone(), edge["keyed"].clone(), edge["crossing"].clone()), (json!("WORK"), json!("WORK"), json!(true), json!(true)));
}

#[test]
fn registering_a_program_runs_none_of_its_boot() {
    let asked = Arc::new(Asked::default());
    let kernel = registered(&asked);
    let _ = value_to_json(&kernel.owners_fact());
    assert_ne!(kernel.program_turn().snapshot_trait("Desk", None).state, "booted", "the boot trait's INIT did not run");
    assert!(asked.0.lock().is_empty(), "nothing asked the host: {:?}", asked.0.lock());
}

#[test]
fn control_program_inputs_owners_on_the_registered_program_gives_the_same_fact() {
    let kernel = registered(&Arc::default());
    let read = value_to_json(&kernel.owners_fact());
    door::run(&kernel.program_turn(), "Probe", None, "GO", Value::Null).expect("the probe runs");
    let snapshot = kernel.program_turn().snapshot_trait("Probe", None);
    let got = serde_json::to_value(&snapshot.entity).unwrap()["got"].clone();
    assert_eq!(snapshot.state, "done", "{got}");
    assert_eq!(got["value"]["owners"], read);
}

/// `Seeder` boot, `Worker` a declared program step on a route page, `Api` and the keyed `Inbox` on an `http` page,
/// `Admin` on a signed-in page, `View` a route trait that writes nothing.
fn access_program() -> OrbitalSchema {
    let sm = |event: &str, effects: Json| {
        json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": event, "effects": effects }] })
    };
    from_json_value(&json!({ "name": "access-facts", "typeContractVersion": 1, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Seeder", "linkedEntity": "Item",
              "stateMachine": sm("INIT", json!([["persist", "batch", [["create", "Item", { "id": "a" }], ["delete", "Item", "b"]]]])) },
            { "name": "Worker", "linkedEntity": "Item",
              "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
              "stateMachine": sm("GO", json!([["fetch", "Item"], ["persist", "upsert", "Item", { "id": "a" }]])) },
            { "name": "Api", "linkedEntity": "Item",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": sm("POST", json!([["emit", "WORK", { "key": "r1" }]])) },
            { "name": "Inbox", "linkedEntity": "Item",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Api" } }],
              "stateMachine": sm("WORK", json!([["persist", "delete", "Item", "a"]])) },
            { "name": "Admin", "linkedEntity": "Item", "stateMachine": sm("LOOK", json!([])) },
            { "name": "View", "linkedEntity": "Item", "stateMachine": sm("LOOK", json!([["set", "@entity.id", "v"]])) },
            { "name": "Named", "linkedEntity": "Item",
              "stateMachine": sm("PICK", json!([["fetch", "Item", { "entityName": "Other" }], ["fetch", "Item", { "entityName": "@payload.kind" }]])) },
            { "name": "Bounded", "linkedEntity": "Item",
              "stateMachine": sm("APPLY", json!([["persist", "batch", "@payload.ops", { "targets": ["Item", "Other"] }]])) },
            { "name": "Open", "linkedEntity": "Item", "stateMachine": sm("APPLY", json!([["persist", "batch", "@payload.ops"]])) },
            { "name": "Guarded", "linkedEntity": "Item",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "CHECK", "guard": ["=", "@Other.id", ["entity/relations", "Item"]] }] } }
        ],
        "pages": [
            { "name": "Home", "path": "/", "traits": [{ "ref": "Worker" }, { "ref": "View" }] },
            { "name": "Admins", "path": "/admin", "access": "authenticated", "traits": [{ "ref": "Admin" }] },
            { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Seeder" }] },
            { "name": "Hooks", "path": "", "protocol": "http", "traits": [{ "ref": "Api" }, { "ref": "Inbox" }] }
        ] },
        { "name": "Side", "entity": { "name": "Other", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] }] }))
    .unwrap()
}

fn access_fact() -> Json {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(access_program()).expect("the program registers");
    value_to_json(&kernel.owners_fact())
}

fn steps_of(fact: &Json, name: &str) -> Vec<Json> {
    fact["steps"].as_array().unwrap().iter().filter(|step| step["trait"] == name).cloned().collect()
}

#[test]
fn the_owners_fact_states_each_traits_declared_boot_and_visitor_placement() {
    let fact = access_fact();
    let of = |name: &str| {
        let row = fact["traits"].as_array().unwrap().iter().find(|t| t["trait"] == name).unwrap_or_else(|| panic!("no trait {name}: {fact}"));
        (row["declaredProgram"].clone(), row["programPlaced"].clone(), row["visitorReachable"].clone())
    };
    assert_eq!(of("Seeder"), (json!(false), json!(true), json!(false)));
    assert_eq!(of("Worker"), (json!(true), json!(true), json!(true)));
    assert_eq!(of("Api"), (json!(false), json!(false), json!(true)));
    assert_eq!(of("Inbox"), (json!(false), json!(false), json!(true)));
    assert_eq!(of("Admin"), (json!(false), json!(false), json!(false)));
    assert_eq!(of("View"), (json!(false), json!(false), json!(true)));
}

#[test]
fn the_owners_fact_lists_each_steps_entity_accesses() {
    let fact = access_fact();
    let step = |name: &str, on: &str, op: &str, via: &str| json!({ "trait": name, "from": "idle", "on": on, "op": op, "entity": "Item", "via": via });
    assert_eq!(steps_of(&fact, "Seeder"), vec![step("Seeder", "INIT", "create", "persist"), step("Seeder", "INIT", "delete", "persist")]);
    assert_eq!(
        steps_of(&fact, "Worker"),
        vec![step("Worker", "GO", "create", "persist"), step("Worker", "GO", "read", "fetch"), step("Worker", "GO", "update", "persist")]
    );
    assert_eq!(
        steps_of(&fact, "Inbox"),
        vec![
            json!({ "trait": "Inbox", "on": "WORK", "op": "create", "entity": "Item", "via": "keyed" }),
            json!({ "trait": "Inbox", "on": "WORK", "op": "delete", "entity": "Item", "via": "keyed" }),
            step("Inbox", "WORK", "delete", "persist")
        ]
    );
}

fn access_row(name: &str, on: &str, op: &str, entity: &str, via: &str) -> Json {
    json!({ "trait": name, "from": "idle", "on": on, "op": op, "entity": entity, "via": via })
}

#[test]
fn a_fetch_with_entity_name_is_listed_under_the_entity_it_reads() {
    assert_eq!(
        steps_of(&access_fact(), "Named"),
        vec![access_row("Named", "PICK", "read", "Other", "fetch"), access_row("Named", "PICK", "read", "unknown", "fetch")]
    );
}

#[test]
fn a_batch_of_run_time_ops_is_listed_under_its_declared_targets() {
    assert_eq!(
        steps_of(&access_fact(), "Bounded"),
        vec![access_row("Bounded", "APPLY", "unknown", "Item", "persist"), access_row("Bounded", "APPLY", "unknown", "Other", "persist")]
    );
}

#[test]
fn a_batch_of_run_time_ops_without_targets_is_listed_as_unknown() {
    assert_eq!(steps_of(&access_fact(), "Open"), vec![access_row("Open", "APPLY", "unknown", "unknown", "persist")]);
}

#[test]
fn a_guards_entity_reads_are_listed() {
    assert_eq!(
        steps_of(&access_fact(), "Guarded"),
        vec![access_row("Guarded", "CHECK", "read", "Item", "relations"), access_row("Guarded", "CHECK", "read", "Other", "binding")]
    );
}

#[test]
fn control_a_trait_that_reads_and_writes_no_entity_has_no_step() {
    let fact = access_fact();
    assert_eq!(steps_of(&fact, "View"), Vec::<Json>::new());
    assert_eq!(steps_of(&fact, "Api"), Vec::<Json>::new());
}

// EXEC-METAL-8: `proc/table` and `proc/self` read the processes the kernel holds.
fn proc_program(grants: Json) -> OrbitalSchema {
    let sm = |transitions: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
    from_json_value(&json!({ "name": "proc-read", "typeContractVersion": 1, "osGrants": grants, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "stateMachine": sm(json!([{ "from": "idle", "to": "idle", "event": "NOTE", "effects": [["set", "@entity.noted", true]] }])) },
            { "name": "Desk", "linkedEntity": "Cart",
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "TABLE", "effects": [["set", "@entity.got", ["proc/table"]]] },
                  { "from": "idle", "to": "idle", "event": "ROWS", "effects": [["set", "@entity.got", ["proc/table", { "kinds": ["row"] }]]] },
                  { "from": "idle", "to": "idle", "event": "ME", "effects": [["set", "@entity.me", ["proc/self"]]] },
                  { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["proc/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
            { "name": "Line", "linkedEntity": "Cart",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.me", ["proc/self"]]] },
                  { "from": "idle", "to": "idle", "event": "TOLD", "effects": [["set", "@entity.by", "@event.source.trait"]] }])) }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn proc_kernel(grants: Json) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(proc_program(grants)).expect("the program registers");
    kernel.serve_here();
    kernel
}

fn proc_granted() -> Json {
    json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] })
}

fn held(kernel: &RuntimeKernel, trait_name: &str, row: Option<&str>, field: &str) -> Json {
    serde_json::to_value(&kernel.program_turn().snapshot_trait(trait_name, row).entity).unwrap()[field].clone()
}

fn ids(table: &Json) -> Vec<String> {
    table.as_array().unwrap_or_else(|| panic!("a table: {table}")).iter().map(|entry| entry["id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn proc_table_lists_a_row_and_a_session_sorted_with_their_kinds() {
    let kernel = proc_kernel(proc_granted());
    door::run(&kernel.program_turn(), "Line", Some("r1"), "WORK", Value::Null).expect("the row steps");
    door::run(&kernel.host_turn(Some("s1")), "View", None, "NOTE", Value::Null).expect("the session steps");
    door::run(&kernel.program_turn(), "Desk", None, "TABLE", Value::Null).expect("the table reads");
    let table = held(&kernel, "Desk", None, "got");
    let listed = ids(&table);
    assert_eq!(listed, { let mut sorted = listed.clone(); sorted.sort(); sorted }, "sorted by id: {table}");
    let kind = |id: &str| table.as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap_or_else(|| panic!("no {id}: {table}"))["kind"].clone();
    assert_eq!((kind("program"), kind("Line#r1"), kind("session:s1")), (json!("program"), json!("row"), json!("session")), "{table}");
    let entry = &table.as_array().unwrap()[0];
    assert_eq!((entry["mailbox"].is_number(), entry["held"].is_boolean(), entry["asking"].is_boolean()), (true, true, true), "{entry}");
}

#[test]
fn control_proc_table_kinds_keeps_only_the_named_kinds() {
    let kernel = proc_kernel(proc_granted());
    door::run(&kernel.program_turn(), "Line", Some("r1"), "WORK", Value::Null).expect("the row steps");
    door::run(&kernel.program_turn(), "Desk", None, "ROWS", Value::Null).expect("the table reads");
    assert_eq!(ids(&held(&kernel, "Desk", None, "got")), vec!["Line#r1".to_string()]);
}

#[test]
fn proc_self_inside_a_row_step_answers_the_rows_process() {
    let kernel = proc_kernel(proc_granted());
    door::run(&kernel.program_turn(), "Line", Some("r1"), "WORK", Value::Null).expect("the row steps");
    let me = held(&kernel, "Line", Some("r1"), "me");
    assert_eq!((me["id"].clone(), me["kind"].clone()), (json!("Line#r1"), json!("row")), "{me}");
}

#[test]
fn control_proc_self_in_a_program_step_answers_the_program() {
    let kernel = proc_kernel(proc_granted());
    door::run(&kernel.program_turn(), "Desk", None, "ME", Value::Null).expect("the step runs");
    let me = held(&kernel, "Desk", None, "me");
    assert_eq!((me["id"].clone(), me["kind"].clone()), (json!("program"), json!("program")), "{me}");
}

#[test]
fn control_proc_reads_without_the_grant_are_denied() {
    let kernel = proc_kernel(json!({ "kernel": [{ "target": "introspect", "kinds": ["read"] }] }));
    let outcomes = door::run(&kernel.program_turn(), "Desk", None, "TABLE", Value::Null).unwrap();
    let failure = format!("{:?}", outcomes.iter().find_map(|(_, hop)| hop.failure.clone()));
    assert!(failure.contains("proc/table: denied"), "{failure}");
}

// EXEC-METAL-8: `proc/submit` runs a typed list of process commands as one ask.
fn proc_all_granted() -> Json {
    json!({ "proc": [
        { "target": "introspect", "kinds": ["read"] },
        { "target": "lifecycle", "kinds": ["create", "drop"] },
        { "target": "mailbox", "kinds": ["post", "take", "hold", "release", "monitor"] }] })
}

/// What a submit answered: `{ value: { answers, failed } }`, or the failure the whole ask met.
fn submit(kernel: &RuntimeKernel, cmds: Json) -> Json {
    door::run(&kernel.program_turn(), "Desk", None, "SUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).expect("the submit runs");
    held(kernel, "Desk", None, "got")
}

/// Run what is runnable now; a turn parked on an ask is not waited for.
fn settle(kernel: &RuntimeKernel) {
    kernel.settle_host_work();
}

/// The host of a calling-thread kernel: drain, then sleep on the kernel's bell until an answer lands, until `done`.
fn settle_until(kernel: &RuntimeKernel, done: impl Fn() -> bool) {
    let bell = kernel.host_wake();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let seen = bell.generation();
        kernel.settle_host_work();
        if done() {
            return;
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        assert!(!left.is_zero(), "the work never ran");
        bell.sleep(seen, Some(left));
    }
}

/// Wait until the row has run the mail ahead of this: its mailbox is in order, and admits nothing while a turn of it
/// waits on an ask, so a later dispatch's own reply comes after.
fn row_ran(kernel: &RuntimeKernel, trait_name: &str, row: &str) {
    let _ = door::run(&kernel.program_turn(), trait_name, Some(row), "SETTLED", Value::Null);
}

fn answers(got: &Json) -> Vec<Json> {
    got["value"]["answers"].as_array().unwrap_or_else(|| panic!("a submit answered: {got}")).clone()
}

fn table(kernel: &RuntimeKernel) -> Json {
    door::run(&kernel.program_turn(), "Desk", None, "TABLE", Value::Null).expect("the table reads");
    held(kernel, "Desk", None, "got")
}

fn entry(table: &Json, id: &str) -> Option<Json> {
    table.as_array().unwrap().iter().find(|entry| entry["id"] == id).cloned()
}

#[test]
fn proc_submit_create_makes_a_row_process_and_answers_its_id() {
    let kernel = proc_kernel(proc_all_granted());
    let got = submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    assert_eq!((got["value"]["failed"].clone(), answers(&got)[0].clone()), (Json::Null, json!({ "id": "Line#r9" })), "{got}");
    let listed = entry(&table(&kernel), "Line#r9").unwrap_or_else(|| panic!("the created row is listed"));
    assert_eq!((listed["kind"].clone(), listed["mailbox"].clone()), (json!("row"), json!(0)), "{listed}");
}

#[test]
fn proc_submit_create_makes_a_session_and_a_store_call() {
    let kernel = proc_kernel(proc_all_granted());
    let got = submit(&kernel, json!([{ "create": { "kind": "session", "key": "s9" } }, { "create": { "kind": "store-call", "key": "k9" } }]));
    assert_eq!(answers(&got), vec![json!({ "id": "session:s9" }), json!({ "id": "store-call:k9" })], "{got}");
    let listed = table(&kernel);
    assert_eq!((entry(&listed, "session:s9").unwrap()["kind"].clone(), entry(&listed, "store-call:k9").unwrap()["kind"].clone()), (json!("session"), json!("store-call")), "{listed}");
}

#[test]
fn control_proc_submit_create_twice_or_a_bad_key_stops_the_list_with_the_kind() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let again = submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    assert_eq!((again["value"]["failed"].clone(), answers(&again)[0]["failure"]["kind"].clone()), (json!(0), json!("exists")), "{again}");
    let bad = submit(&kernel, json!([{ "create": { "kind": "row", "key": "no-hash" } }]));
    assert_eq!(answers(&bad)[0]["failure"]["kind"], "invalid", "{bad}");
}

#[test]
fn proc_submit_create_without_the_lifecycle_grant_is_refused() {
    let kernel = proc_kernel(json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }, { "target": "introspect", "kinds": ["read"] }] }));
    let got = submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    assert_eq!((got["value"]["failed"].clone(), answers(&got)[0]["failure"]["kind"].clone()), (json!(0), json!("denied")), "{got}");
    assert!(entry(&table(&kernel), "Line#r9").is_none(), "nothing was made");
}

#[test]
fn proc_submit_drop_removes_the_process() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    assert!(entry(&table(&kernel), "Line#r9").is_some(), "control: it is there before the drop");
    let got = submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    assert!(entry(&table(&kernel), "Line#r9").is_none(), "the dropped process is gone");
}

#[test]
fn a_drop_runs_as_the_targets_own_last_message() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let got = submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    let recorded = kernel.recorded_schedule();
    assert!(recorded.iter().any(|entry| entry.message() == RecordedMessage::Drop && entry.process == "Line#r9"), "{recorded:?}");
}

#[test]
fn control_proc_submit_drop_of_an_unknown_process_or_the_program_is_refused() {
    let kernel = proc_kernel(proc_all_granted());
    let unknown = submit(&kernel, json!([{ "drop": { "id": "Line#nobody" } }]));
    assert_eq!(answers(&unknown)[0]["failure"]["kind"], "not-found", "{unknown}");
    let program = submit(&kernel, json!([{ "drop": { "id": "program" } }]));
    assert_eq!(answers(&program)[0]["failure"]["kind"], "invalid", "{program}");
}

#[test]
fn proc_submit_post_then_take_hands_the_message_back_in_order() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "hold": { "id": "Line#r9" } }]));
    let posted = submit(&kernel, json!([
        { "post": { "id": "Line#r9", "message": { "event": "PING", "payload": { "n": 1 } } } },
        { "post": { "id": "Line#r9", "message": { "event": "PONG" } } }]));
    assert_eq!(posted["value"]["failed"], Json::Null, "{posted}");
    assert_eq!(entry(&table(&kernel), "Line#r9").unwrap()["mailbox"], 2, "both are waiting");
    let taken = submit(&kernel, json!([{ "take": { "id": "Line#r9" } }, { "take": { "id": "Line#r9" } }, { "take": { "id": "Line#r9" } }]));
    assert_eq!(
        answers(&taken),
        vec![json!({ "event": "PING", "payload": { "n": 1 } }), json!({ "event": "PONG", "payload": null }), Json::Null],
        "first in, first out, then none: {taken}"
    );
}

#[test]
fn proc_submit_take_except_skips_the_listed_events_and_keeps_their_order() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "hold": { "id": "Line#r9" } }]));
    submit(&kernel, json!([
        { "post": { "id": "Line#r9", "message": { "event": "A" } } },
        { "post": { "id": "Line#r9", "message": { "event": "B" } } },
        { "post": { "id": "Line#r9", "message": { "event": "C" } } }]));
    let skipped = submit(&kernel, json!([{ "take": { "id": "Line#r9", "except": ["A"] } }]));
    assert_eq!(answers(&skipped), vec![json!({ "event": "B", "payload": null })], "{skipped}");
    let rest = submit(&kernel, json!([{ "take": { "id": "Line#r9" } }, { "take": { "id": "Line#r9" } }, { "take": { "id": "Line#r9" } }]));
    assert_eq!(
        answers(&rest),
        vec![json!({ "event": "A", "payload": null }), json!({ "event": "C", "payload": null }), Json::Null],
        "the skipped message kept its place: {rest}"
    );
}

#[test]
fn control_proc_submit_take_with_every_message_excepted_answers_null_and_keeps_the_mail() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "hold": { "id": "Line#r9" } }]));
    submit(&kernel, json!([
        { "post": { "id": "Line#r9", "message": { "event": "A" } } },
        { "post": { "id": "Line#r9", "message": { "event": "B" } } }]));
    let none = submit(&kernel, json!([{ "take": { "id": "Line#r9", "except": ["A", "B"] } }]));
    assert_eq!(answers(&none), vec![Json::Null], "{none}");
    assert_eq!(entry(&table(&kernel), "Line#r9").unwrap()["mailbox"], 2, "both are still waiting");
}

// A post is an ordinary delivery in the process's one mailbox: a message nobody takes is run by the trait as a delivery.
#[test]
fn proc_submit_a_posted_message_nobody_takes_is_delivered_to_the_trait() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
    row_ran(&kernel, "Line", "r9");
    assert_eq!(held(&kernel, "Line", Some("r9"), "me")["id"], json!("Line#r9"), "the row's WORK transition ran on the posted event");
}

#[test]
fn control_proc_submit_a_taken_message_is_not_delivered_to_the_trait() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "hold": { "id": "Line#r9" } }, { "post": { "id": "Line#r9", "message": { "event": "WORK" } } }, { "take": { "id": "Line#r9" } }, { "release": { "id": "Line#r9" } }]));
    settle(&kernel);
    assert_eq!(held(&kernel, "Line", Some("r9"), "me"), Json::Null, "nothing was left to deliver");
}

#[test]
fn control_proc_submit_post_to_the_program_or_a_session_without_a_trait_or_with_an_undeclared_trait_is_refused() {
    let kernel = proc_kernel(proc_all_granted());
    let bare = submit(&kernel, json!([{ "post": { "id": "program", "message": { "event": "PING" } } }]));
    assert_eq!(answers(&bare)[0]["failure"]["kind"], "invalid", "{bare}");
    let undeclared = submit(&kernel, json!([{ "post": { "id": "program", "trait": "Nope", "message": { "event": "PING" } } }]));
    assert_eq!(answers(&undeclared)[0]["failure"]["kind"], "invalid", "{undeclared}");
    submit(&kernel, json!([{ "create": { "kind": "session", "key": "me" } }]));
    let undeclared_session = submit(&kernel, json!([{ "post": { "id": "session:me", "trait": "Nope", "message": { "event": "NOTE" } } }]));
    assert_eq!(answers(&undeclared_session)[0]["failure"]["kind"], "invalid", "{undeclared_session}");
    let no_trait = submit(&kernel, json!([{ "post": { "id": "session:me", "message": { "event": "NOTE" } } }]));
    assert_eq!(answers(&no_trait)[0]["failure"]["kind"], "invalid", "{no_trait}");
}

#[test]
fn proc_submit_post_to_the_program_delivers_to_its_program_wide_trait() {
    let kernel = proc_kernel(proc_all_granted());
    assert_eq!(held(&kernel, "Desk", None, "me"), Json::Null, "control: Desk has not run ME");
    let got = submit(&kernel, json!([{ "post": { "id": "program", "trait": "Desk", "message": { "event": "ME" } } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    settle_until(&kernel, || held(&kernel, "Desk", None, "me") != Json::Null);
    assert_eq!(held(&kernel, "Desk", None, "me")["id"], json!("program"), "Desk ran the posted ME");
}

#[test]
fn o5_a_posted_delivery_names_its_poster() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    submit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "TOLD" } } }]));
    settle_until(&kernel, || held(&kernel, "Line", Some("r9"), "by") != Json::Null);
    assert_eq!(held(&kernel, "Line", Some("r9"), "by"), json!("Desk"));
}

#[test]
fn control_o5_the_recipient_steps_on_the_post() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    submit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
    settle_until(&kernel, || held(&kernel, "Line", Some("r9"), "me") != Json::Null);
    assert_eq!(held(&kernel, "Line", Some("r9"), "me")["id"], json!("Line#r9"));
}

#[test]
fn proc_submit_post_to_a_session_delivers_to_its_session_trait() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "session", "key": "me" } }, { "hold": { "id": "session:me" } }]));
    let got = submit(&kernel, json!([{ "post": { "id": "session:me", "trait": "View", "message": { "event": "NOTE" } } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    assert_eq!(entry(&table(&kernel), "session:me").unwrap()["mailbox"], 1, "the held session process has the post waiting");
}

#[test]
fn proc_submit_post_to_a_session_accepts_a_program_wide_trait() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "session", "key": "me" } }, { "hold": { "id": "session:me" } }]));
    let got = submit(&kernel, json!([{ "post": { "id": "session:me", "trait": "Desk", "message": { "event": "ASK" } } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    assert_eq!(entry(&table(&kernel), "session:me").unwrap()["mailbox"], 1, "{got}");
}

#[test]
fn control_proc_submit_post_to_a_row_of_another_trait_is_refused() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "hold": { "id": "Line#r9" } }]));
    let got = submit(&kernel, json!([{ "post": { "id": "Line#r9", "trait": "Desk", "message": { "event": "WORK" } } }]));
    assert_eq!(answers(&got)[0]["failure"]["kind"], "invalid", "{got}");
}

#[test]
fn proc_table_rows_report_arrival_and_rank() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([
        { "create": { "kind": "row", "key": "Line#r1" } }, { "hold": { "id": "Line#r1" } },
        { "create": { "kind": "row", "key": "Line#r2" } }, { "hold": { "id": "Line#r2" } },
        { "post": { "id": "Line#r2", "message": { "event": "WORK" } } },
        { "post": { "id": "Line#r1", "message": { "event": "WORK" } } }]));
    let listed = table(&kernel);
    let (r1, r2) = (entry(&listed, "Line#r1").unwrap(), entry(&listed, "Line#r2").unwrap());
    assert!(r2["arrival"].as_u64().unwrap() < r1["arrival"].as_u64().unwrap(), "r2 was posted first: {listed}");
    assert_eq!((r1["rank"].clone(), r2["rank"].clone()), (json!(1), json!(1)), "{listed}");
}

#[test]
fn control_proc_table_a_process_without_mail_reports_arrival_zero() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let listed = entry(&table(&kernel), "Line#r9").unwrap();
    assert_eq!((listed["arrival"].clone(), listed["rank"].clone()), (json!(0), json!(1)), "{listed}");
}

// Paired with `proc_submit_a_posted_message_nobody_takes_is_delivered_to_the_trait`, the native guest that runs posted mail.
#[test]
fn a_lolo_guests_posted_mail_waits_for_its_opener_to_take_it() {
    let kernel = proc_kernel(proc_all_granted());
    kernel.hold_mail_for_opener();
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
    settle(&kernel);
    assert_eq!(held(&kernel, "Line", Some("r9"), "me"), Json::Null, "the row did not run the posted event");
    assert_eq!(entry(&table(&kernel), "Line#r9").unwrap()["mailbox"], 1, "the post waits");
    let taken = submit(&kernel, json!([{ "take": { "id": "Line#r9" } }]));
    assert_eq!(answers(&taken)[0]["event"], "WORK", "{taken}");
}

#[test]
fn a_held_post_does_not_block_a_kernel_step_of_the_same_process() {
    let kernel = proc_kernel(proc_all_granted());
    kernel.hold_mail_for_opener();
    submit(&kernel, json!([{ "post": { "id": "program", "trait": "Desk", "message": { "event": "ME" } } }]));
    assert_eq!(entry(&table(&kernel), "program").unwrap()["mailbox"], 1, "the post waits for the opener");
    door::run(&kernel.program_turn(), "Desk", None, "ME", Value::Null).expect("the program's own step completes beside the held mail");
    assert_eq!(held(&kernel, "Desk", None, "me")["id"], json!("program"), "the step ran");
    let taken = submit(&kernel, json!([{ "take": { "id": "program" } }]));
    assert_eq!(answers(&taken)[0]["event"], "ME", "{taken}");
}

#[test]
fn control_a_take_after_a_kernel_step_answers_the_held_mail_in_order() {
    let kernel = proc_kernel(proc_all_granted());
    kernel.hold_mail_for_opener();
    submit(&kernel, json!([
        { "post": { "id": "program", "trait": "Desk", "message": { "event": "A" } } },
        { "post": { "id": "program", "trait": "Desk", "message": { "event": "B" } } }]));
    door::run(&kernel.program_turn(), "Desk", None, "ME", Value::Null).expect("the step runs");
    let taken = submit(&kernel, json!([{ "take": { "id": "program" } }, { "take": { "id": "program" } }]));
    assert_eq!((answers(&taken)[0]["event"].clone(), answers(&taken)[1]["event"].clone()), (json!("A"), json!("B")), "{taken}");
}

#[test]
fn a_full_opener_mailbox_refuses_the_post_as_mailbox_full() {
    let kernel = proc_kernel(proc_all_granted());
    kernel.hold_mail_for_opener();
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let post = || json!({ "post": { "id": "Line#r9", "message": { "event": "PING" } } });
    let bound = 65_536usize;
    let got = submit(&kernel, Json::Array((0..=bound).map(|_| post()).collect()));
    assert_eq!(got["value"]["failed"], json!(bound), "the post past the bound is the one that failed");
    assert_eq!(answers(&got)[bound]["failure"]["kind"], "mailbox-full", "{}", answers(&got)[bound]);
    assert_eq!(answers(&got)[bound - 1], json!({}), "control: the post at the bound was accepted");
}

#[test]
fn control_proc_submit_take_of_a_kernel_message_kind_or_an_unknown_process_is_refused() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let kind = submit(&kernel, json!([{ "take": { "id": "Line#r9", "kind": "call" } }]));
    assert_eq!(answers(&kind)[0]["failure"]["kind"], "invalid", "{kind}");
    let unknown = submit(&kernel, json!([{ "take": { "id": "Line#nobody" } }]));
    assert_eq!(answers(&unknown)[0]["failure"]["kind"], "not-found", "{unknown}");
}

#[test]
fn proc_submit_post_past_the_mailbox_bound_answers_mailbox_full() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let post = || json!({ "post": { "id": "Line#r9", "message": { "event": "PING" } } });
    let bound = 65_536usize;
    let hold = json!({ "hold": { "id": "Line#r9" } });
    let got = submit(&kernel, Json::Array(std::iter::once(hold).chain((0..=bound).map(|_| post())).collect()));
    assert_eq!(got["value"]["failed"], json!(bound + 1), "the post past the native bound is the one that failed");
    assert_eq!(answers(&got)[bound + 1]["failure"]["kind"], "mailbox-full", "refused, never silently");
    assert_eq!(answers(&got)[bound], json!({}), "control: the post at the bound was accepted");
}

#[test]
fn proc_submit_hold_parks_the_process_and_release_gives_it_back() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    submit(&kernel, json!([{ "hold": { "id": "Line#r9" } }]));
    assert_eq!(entry(&table(&kernel), "Line#r9").unwrap()["held"], true, "held");
    let released = submit(&kernel, json!([{ "release": { "id": "Line#r9" } }]));
    assert_eq!(released["value"]["failed"], Json::Null, "{released}");
    assert_eq!(entry(&table(&kernel), "Line#r9").unwrap()["held"], false, "released");
}

#[test]
fn control_proc_submit_release_without_a_hold_is_refused() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let got = submit(&kernel, json!([{ "release": { "id": "Line#r9" } }]));
    assert_eq!(answers(&got)[0]["failure"]["kind"], "invalid", "{got}");
}

#[test]
fn proc_submit_monitor_registers_and_answers_ok_and_a_missing_process_is_refused() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let got = submit(&kernel, json!([{ "monitor": { "id": "Line#r9" } }]));
    assert_eq!((got["value"]["failed"].clone(), answers(&got)[0].clone()), (Json::Null, json!({})), "{got}");
    let missing = submit(&kernel, json!([{ "monitor": { "id": "Line#nobody" } }]));
    assert_eq!(answers(&missing)[0]["failure"]["kind"], "not-found", "control: {missing}");
}

#[test]
fn proc_submit_n_commands_in_one_list_equal_n_single_submits() {
    let commands = vec![
        json!({ "create": { "kind": "row", "key": "Line#r9" } }),
        json!({ "hold": { "id": "Line#r9" } }),
        json!({ "post": { "id": "Line#r9", "message": { "event": "PING", "payload": { "n": 1 } } } }),
        json!({ "take": { "id": "Line#r9" } }),
        json!({ "release": { "id": "Line#r9" } }),
    ];
    let listed = proc_kernel(proc_all_granted());
    let together = submit(&listed, Json::Array(commands.clone()));
    assert_eq!(together["value"]["failed"], Json::Null, "{together}");
    let singles = proc_kernel(proc_all_granted());
    let apart: Vec<Json> = commands.iter().map(|command| answers(&submit(&singles, json!([command])))[0].clone()).collect();
    assert_eq!(answers(&together), apart, "one answer per command, the same as when each went alone");
    assert_eq!(table(&listed), table(&singles), "the same processes are left");
}

#[test]
fn proc_submit_a_failing_middle_command_stops_the_list_and_later_commands_do_not_run() {
    let kernel = proc_kernel(proc_all_granted());
    let got = submit(&kernel, json!([
        { "create": { "kind": "row", "key": "Line#r7" } },
        { "drop": { "id": "Line#nobody" } },
        { "create": { "kind": "row", "key": "Line#r8" } }]));
    assert_eq!(got["value"]["failed"], 1, "{got}");
    let all = answers(&got);
    assert_eq!((all[0].clone(), all[1]["failure"]["kind"].clone(), all[2].clone()), (json!({ "id": "Line#r7" }), json!("not-found"), json!("skipped")), "{got}");
    let listed = table(&kernel);
    assert_eq!((entry(&listed, "Line#r7").is_some(), entry(&listed, "Line#r8").is_none()), (true, true), "the command before ran and the one after did not: {listed}");
}

#[test]
fn proc_submit_a_failed_list_gives_back_the_holds_it_took() {
    let kernel = proc_kernel(proc_all_granted());
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let got = submit(&kernel, json!([{ "hold": { "id": "Line#r9" } }, { "drop": { "id": "Line#nobody" } }]));
    assert_eq!(got["value"]["failed"], 1, "{got}");
    assert_eq!(entry(&table(&kernel), "Line#r9").unwrap()["held"], false, "the failed list's hold was given back");
}

// EXEC-CONC (P-092 Phase 6): a monitored process's end or crash reaches each monitor as `$PROC_DOWN`, heard by `listens`.
fn monitor_program() -> OrbitalSchema {
    monitor_program_of(json!([{ "event": "$PROC_DOWN", "triggers": "DOWN", "key": "@payload.id" }]), None)
}

fn monitor_program_of(watch_listens: Json, sentinel: Option<Json>) -> OrbitalSchema {
    let sm = |transitions: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
    let sentinel = sentinel.unwrap_or_else(|| json!({ "name": "Idle", "linkedEntity": "Cart", "stateMachine": sm(json!([])) }));
    from_json_value(&json!({ "name": "proc-monitor", "typeContractVersion": 1, "osGrants": proc_all_granted(), "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            sentinel,
            { "name": "Desk", "linkedEntity": "Cart",
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["proc/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
            { "name": "Watch", "linkedEntity": "Cart",
              "listens": watch_listens,
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "MON", "effects": [["proc/submit", [{ "monitor": { "id": "Line#r9" } }], { "emit": { "success": "MONITORED", "failure": "MONITORED" } }]] },
                  { "from": "idle", "to": "idle", "event": "MONITORED" },
                  { "from": "idle", "to": "idle", "event": "DOWN", "effects": [["set", "@entity.down", "@payload"]] }])) },
            { "name": "Line", "linkedEntity": "Cart",
              "emits": [{ "event": "TALLY", "scope": "external", "payloadSchema": [{ "name": "n", "type": "number" }] }],
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "WORK" },
                  { "from": "idle", "to": "idle", "event": "BOOM", "effects": [["emit", "TALLY", { "n": "not a number" }]] }])) }
        ],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Watch" }, { "ref": "Line" }, { "ref": "Sentinel" }] }] }] }))
    .unwrap()
}

fn monitored() -> Arc<RuntimeKernel> {
    let kernel = monitored_of(monitor_program());
    submit(&kernel, json!([{ "hold": { "id": "Watch#w1" } }]));
    kernel
}

fn monitored_of(program: OrbitalSchema) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(program).expect("the program registers");
    kernel.serve_here();
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "create": { "kind": "row", "key": "Watch#w1" } }]));
    door::run(&kernel.program_turn(), "Watch", Some("w1"), "MON", Value::Null).expect("the watcher monitors the line");
    kernel
}

fn taken(kernel: &RuntimeKernel, id: &str) -> Json {
    answers(&submit(kernel, json!([{ "take": { "id": id } }])))[0].clone()
}

#[test]
fn proc_down_a_monitored_row_that_ends_is_heard_by_its_monitors_listens_as_ended() {
    let kernel = monitored();
    submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    let heard = taken(&kernel, "Watch#w1");
    assert_eq!((heard["event"].clone(), heard["payload"]["id"].clone(), heard["payload"]["reason"].clone()), (json!("DOWN"), json!("Line#r9"), json!("ended")), "{heard}");
}

#[test]
fn proc_down_a_monitored_rows_failed_turn_is_heard_as_crashed_with_its_error() {
    let kernel = monitored();
    submit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "BOOM", "payload": {} } } }]));
    row_ran(&kernel, "Line", "r9");
    let heard = taken(&kernel, "Watch#w1");
    assert_eq!((heard["event"].clone(), heard["payload"]["reason"].clone()), (json!("DOWN"), json!("crashed")), "{heard}");
    assert!(heard["payload"]["error"].as_str().is_some_and(|error| !error.is_empty()), "{heard}");
}

#[test]
fn control_proc_down_an_unmonitored_crash_tells_no_listener_and_a_live_row_is_not_down() {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(monitor_program()).expect("the program registers");
    kernel.serve_here();
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "create": { "kind": "row", "key": "Watch#w1" } }]));
    submit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "BOOM", "payload": {} } } }]));
    submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    assert_eq!(taken(&kernel, "Watch#w1"), Json::Null, "no $PROC_DOWN reached a row that monitored nothing");
}

fn guarded_watch(when: Json) -> Arc<RuntimeKernel> {
    monitored_of(monitor_program_of(json!([{ "event": "$PROC_DOWN", "triggers": "DOWN", "key": "@payload.id", "guard": when, "payloadMapping": { "who": "@payload.id" } }]), None))
}

#[test]
fn proc_down_a_listens_when_that_rejects_the_payload_does_not_fire() {
    let kernel = guarded_watch(json!(["=", "@payload.reason", "crashed"]));
    submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    submit(&kernel, json!([{ "release": { "id": "Watch#w1" } }]));
    row_ran(&kernel, "Watch", "w1");
    assert_eq!(held(&kernel, "Watch", Some("w1"), "down"), Json::Null, "the guard saw reason ended and blocked the delivery");
}

#[test]
fn control_proc_down_a_matching_when_fires_and_its_with_mapping_is_applied() {
    let kernel = guarded_watch(json!(["=", "@payload.reason", "ended"]));
    submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    submit(&kernel, json!([{ "release": { "id": "Watch#w1" } }]));
    row_ran(&kernel, "Watch", "w1");
    assert_eq!(held(&kernel, "Watch", Some("w1"), "down"), json!({ "who": "Line#r9" }));
}

fn sentinel_program() -> OrbitalSchema {
    let sentinel = json!({ "name": "Sentinel", "linkedEntity": "Cart",
        "listens": [{ "event": "$PROC_DOWN", "triggers": "DOWN" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "MON", "effects": [["proc/submit", "@payload.cmds", { "emit": { "success": "MONITORED", "failure": "MONITORED" } }]] },
            { "from": "idle", "to": "idle", "event": "MONITORED" },
            { "from": "idle", "to": "idle", "event": "DOWN", "effects": [["set", "@entity.down", "@payload"]] }] } });
    monitor_program_of(json!([]), Some(sentinel))
}

fn sentinel_monitoring(id: &str) -> Arc<RuntimeKernel> {
    let kernel = monitored_of(sentinel_program());
    let cmds = from_json_value::<Value>(&json!({ "cmds": [{ "monitor": { "id": id } }] })).unwrap();
    door::run(&kernel.program_turn(), "Sentinel", None, "MON", cmds).expect("the sentinel monitors");
    kernel
}

#[test]
fn proc_down_a_program_trait_monitor_hears_it() {
    let kernel = sentinel_monitoring("Line#r9");
    submit(&kernel, json!([{ "drop": { "id": "Line#r9" } }]));
    settle_until(&kernel, || held(&kernel, "Sentinel", None, "down") != Json::Null);
    let down = held(&kernel, "Sentinel", None, "down");
    assert_eq!((down["id"].clone(), down["reason"].clone()), (json!("Line#r9"), json!("ended")), "{down}");
}

fn unkeyed_probe_program() -> OrbitalSchema {
    let sm = |transitions: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
    let monitor = |event: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [["proc/submit", [{ "monitor": { "id": "Line#r9" } }], { "emit": { "success": "ANSWER", "failure": "ANSWER" } }]] });
    from_json_value(&json!({ "name": "proc-unkeyed", "typeContractVersion": 1, "osGrants": proc_all_granted(), "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Cart",
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["proc/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
            { "name": "Line", "linkedEntity": "Cart", "stateMachine": sm(json!([])) },
            { "name": "Probe", "linkedEntity": "Cart",
              "stateMachine": sm(json!([monitor("MON"), { "from": "idle", "to": "idle", "event": "ANSWER", "effects": [["set", "@entity.answer", "@payload"]] }])) }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Probe" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn unkeyed_probe_kernel() -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(unkeyed_probe_program()).expect("the program registers");
    kernel.serve_here();
    submit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    kernel
}

#[test]
fn proc_submit_a_monitor_from_an_unkeyed_traits_row_is_refused_as_invalid() {
    let kernel = unkeyed_probe_kernel();
    door::run(&kernel.program_turn(), "Probe", Some("p1"), "MON", Value::Null).expect("the probe row steps");
    let answer = held(&kernel, "Probe", Some("p1"), "answer");
    assert_eq!(answer["value"]["failed"], 0, "{answer}");
    assert_eq!(answer["value"]["answers"][0]["failure"]["kind"], "invalid", "{answer}");
    let message = answer["value"]["answers"][0]["failure"]["message"].as_str().unwrap_or_default().to_string();
    assert!(message.contains("give the trait's $PROC_DOWN listen a key"), "{message}");
}

#[test]
fn control_proc_submit_a_monitor_from_an_unkeyed_traits_singleton_still_registers() {
    let kernel = unkeyed_probe_kernel();
    door::run(&kernel.program_turn(), "Probe", None, "MON", Value::Null).expect("the probe steps");
    let answer = held(&kernel, "Probe", None, "answer");
    assert_eq!(answer["value"]["failed"], Json::Null, "{answer}");
}

#[test]
fn proc_down_a_monitored_session_that_ends_notifies_with_ended() {
    let kernel = monitored_of(sentinel_program());
    submit(&kernel, json!([{ "create": { "kind": "session", "key": "tab-a" } }]));
    let cmds = from_json_value::<Value>(&json!({ "cmds": [{ "monitor": { "id": "session:tab-a" } }] })).unwrap();
    door::run(&kernel.program_turn(), "Sentinel", None, "MON", cmds).expect("the sentinel monitors the session");
    kernel.free_session("tab-a");
    settle_until(&kernel, || held(&kernel, "Sentinel", None, "down") != Json::Null);
    let down = held(&kernel, "Sentinel", None, "down");
    assert_eq!(down["reason"], json!("ended"), "{down}");
}

/// `body` on its own thread; the test fails, never hangs, when it has not ended in five seconds.
fn bounded<T: Send + 'static>(what: &str, body: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(body()));
    ended.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_else(|why| panic!("{what}: {why}"))
}

/// A substrate ask that says it began and answers only once released.
struct Gated {
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl SubstrateHandler for Gated {
    fn run(&self, _op: &str, _args: &[Value]) -> Result<Value, SubstrateFailure> {
        let _ = self.entered.send(());
        let _ = self.release.lock().recv_timeout(std::time::Duration::from_secs(20));
        Ok(Value::Null)
    }
}

// EXEC-CONC-9a: a settle owns no reply, so another caller's ask still out does not hold it; the dispatch that does own
// the reply waits for the answer.
#[test]
fn a_settle_returns_while_another_dispatchs_ask_is_out_and_that_dispatch_waits_for_it() {
    let (entered, began) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.substrate_handler = Some(Arc::new(Gated { entered, release: Mutex::new(released) }) as Arc<dyn SubstrateHandler>);
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(program()).expect("the program registers");
    kernel.serve_here();
    let (done, waiter) = std::sync::mpsc::channel();
    let owner = Arc::clone(&kernel);
    std::thread::spawn(move || done.send(door::run(&owner.program_turn(), "Desk", None, "INIT", Value::Null).map(|_| ())));
    began.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask began");
    let other = Arc::clone(&kernel);
    bounded("a settle waited for another dispatch's ask", move || other.settle_host_work());
    assert!(waiter.try_recv().is_err(), "control: the dispatch's reply waits for its ask");
    release.send(()).expect("the ask is waiting");
    waiter.recv_timeout(std::time::Duration::from_secs(5)).expect("the dispatch ends").expect("the dispatch runs");
    assert_eq!(kernel.program_turn().snapshot_trait("Desk", None).state, "booted");
}

/// A `call-service` handler that settles the kernel it answers for.
struct Settling {
    kernel: std::sync::OnceLock<std::sync::Weak<RuntimeKernel>>,
    returned: std::sync::mpsc::Sender<()>,
}

impl ServiceHandler for Settling {
    fn call(&self, _service: &str, _method: &str, _args: &Value, _key: Option<&str>, _caller: Option<&ServiceCaller>) -> Result<Value, String> {
        if let Some(kernel) = self.kernel.get().and_then(std::sync::Weak::upgrade) {
            kernel.settle_host_work();
            let _ = self.returned.send(());
        }
        Ok(Value::Null)
    }

    fn cancel(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }
}

// EXEC-CONC-3: the I/O worker that answers an ask runs no turn; the reply lands on the host thread that drains.
#[test]
fn every_turn_of_a_calling_thread_kernel_runs_on_a_host_callers_thread() {
    let (entered, began) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.substrate_handler = Some(Arc::new(Gated { entered, release: Mutex::new(released) }) as Arc<dyn SubstrateHandler>);
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(program()).expect("the program registers");
    kernel.serve_here();
    let start = event_start("Desk".to_string(), None, "INIT".to_string(), Value::Null, None, None, None);
    let reply = kernel.program_turn().post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer);
    let (ran_on, heard) = std::sync::mpsc::channel();
    reply.when_ready(move |_| {
        let _ = ran_on.send(std::thread::current().id());
    });
    kernel.settle_host_work();
    began.recv_timeout(std::time::Duration::from_secs(5)).expect("the ask began");
    release.send(()).expect("the ask is waiting");
    assert!(heard.recv_timeout(std::time::Duration::from_secs(1)).is_err(), "a turn ran with no host call in progress");
    let mut ran = None;
    let bell = kernel.host_wake();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while ran.is_none() {
        let seen = bell.generation();
        kernel.settle_host_work();
        ran = heard.try_recv().ok();
        let left = until.saturating_duration_since(std::time::Instant::now());
        assert!(!left.is_zero(), "the dispatch never ended");
        if ran.is_none() {
            bell.sleep(seen, Some(left));
        }
    }
    assert_eq!(ran, Some(std::thread::current().id()));
    assert_eq!(kernel.program_turn().snapshot_trait("Desk", None).state, "booted");
}

// A step's keyed call runs on a scoped thread while the step's other ask is out: a settle there waits for neither.
#[test]
fn a_keyed_service_handler_that_settles_returns() {
    let (returned, heard) = std::sync::mpsc::channel();
    let handler = Arc::new(Settling { kernel: std::sync::OnceLock::new(), returned });
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.service_handler = Some(Arc::clone(&handler) as Arc<dyn ServiceHandler>);
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel
        .register_schema(
            from_json_value(&json!({ "name": "settling", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Runner", "linkedEntity": "Job",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["call-service", "svc", "work", {}, { "key": "job", "emit": { "success": "DONE" } }],
                            ["program/inputs", { "owners": true }, { "emit": { "success": "DONE", "failure": "DONE" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE" }] } }] }] }))
            .unwrap(),
        )
        .expect("the program registers");
    kernel.serve_here();
    let _ = handler.kernel.set(Arc::downgrade(&kernel));
    let owner = Arc::clone(&kernel);
    bounded("the dispatch", move || door::run(&owner.program_turn(), "Runner", None, "GO", Value::Null).map(|_| ())).expect("the dispatch runs");
    heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the handler's settle returned");
}
