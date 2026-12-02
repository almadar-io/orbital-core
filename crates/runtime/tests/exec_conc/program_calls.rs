//! EXEC-CONC-13 (owner 2026-11-30 night, P-058 step 4d): a viewer's unit on the program's own state (a `boot`
//! singleton) is a call to the program's kernel. The program's mailbox runs it as one message on the program's kernel,
//! so the program's singletons still step on the program's kernel one after the other; the viewer's dispatch keeps its
//! own kernel's thread meanwhile and applies the reply where it popped the unit. Each test has a twin on one kernel.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

/// A viewer's `View` bumps the program's `Counter`, which answers with its count; `View` records it.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "program-calls", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [{ "event": "BUMP", "scope": "external" }],
            "listens": [{ "event": "BUMPED", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Counter" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "BUMP", {}]] },
                { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.count"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
        "traits": [{ "name": "Counter", "linkedEntity": "Tally",
            "emits": [{ "event": "BUMPED", "scope": "external", "payloadSchema": [{ "name": "count", "type": "number" }] }],
            "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "BUMP", "effects": [
                    ["set", "@entity.count", ["+", "@entity.count", 1]],
                    ["emit", "BUMPED", { "count": "@entity.count" }]] }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Counter" }] }]
    }] }))
    .unwrap()
}

fn field(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, name: &str) -> serde_json::Value {
    let _viewer = session.map(|session| kernel.enter_session(session));
    serde_json::to_value(&kernel.snapshot_trait(trait_name, None).entity).unwrap()[name].clone()
}

fn hit(kernel: &RuntimeKernel, session: &str) {
    let _viewer = kernel.enter_session(session);
    kernel.dispatch("View", None, "HIT", Value::Null).expect("HIT ran");
}

// The unit of a viewer's dispatch that steps the program's singleton runs on the program's kernel; the viewer's own
// units run on its session kernel.
#[test]
fn a_viewers_unit_on_a_program_singleton_steps_on_the_programs_kernel() {
    let kernel = super::owner_kernels::served_with(program());
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    hit(&kernel, "s1");
    let begins: Vec<String> = schedule.passed().into_iter().filter(|p| p.ends_with(":unit-begin")).collect();
    assert!(begins.first().is_some_and(|p| p.starts_with("scheduler-")), "the viewer's own unit steps on its session kernel: {begins:?}");
    assert!(begins.iter().any(|p| p == "program:unit-begin"), "the singleton's unit stepped on the viewer's session kernel, none on the program's: {begins:?}");
    assert_eq!(field(&kernel, None, "Counter", "count"), json!(1.0));
}

// The viewer reads what the program's singleton answered in the same dispatch, as one kernel stepping it in place does,
// and every viewer's call reaches the singleton once.
#[test]
fn a_session_to_program_to_session_cascade_reads_what_the_singleton_answered() {
    let served = super::owner_kernels::served_with(program());
    let single: Arc<RuntimeKernel> = Arc::new(crate::support::TestKernel::server().register(program()));
    for kernel in [served, single] {
        for session in ["s1", "s2", "s3"] {
            hit(&kernel, session);
        }
        assert_eq!(field(&kernel, None, "Counter", "count"), json!(3.0), "every viewer's call reached the singleton once");
        assert_eq!(field(&kernel, Some("s3"), "View", "seen"), json!(3.0), "the last viewer saw the count its own call made");
    }
}
