use orbital_core_base::json_value::from_json_value;
use super::*;

fn kernel_with_program() -> RuntimeKernel {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(crate::entity_source::InMemoryEntityCache::new()),
        KernelConfig::default(),
    );
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "Notes",
        "typeContractVersion": 1, "orbitals": [{
            "name": "NotesOrbital",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{
                "name": "NoteView", "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "INIT" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
                }
            }],
            "pages": []
        }]
    })))
    .expect("schema");
    kernel.register_schema(schema).expect("registers");
    kernel
}

fn fork_of(kernel: &RuntimeKernel) -> RuntimeKernel {
    kernel
        .fork_session(
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::default(),
        )
        .expect("forks")
}

#[test]
fn a_fork_shares_the_registered_program() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let (ours, theirs) = (template.registry.schemas.read(), fork.registry.schemas.read());
    assert!(
        Arc::ptr_eq(&ours["Notes"], &theirs["Notes"]),
        "the fork must share the program, not copy it"
    );
}

#[test]
fn a_fork_shares_the_registered_trait_definitions() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let ours = template.registry.trait_definitions.read()["NoteView"].clone();
    let theirs = fork.registry.trait_definitions.read()["NoteView"].clone();
    assert!(
        Arc::ptr_eq(&ours, &theirs),
        "the fork's state machine must share the definition, not copy it"
    );
}

#[test]
fn control_a_program_registered_on_a_fork_stays_on_that_fork() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let mut other = (*fork.registry.schemas.read()["Notes"]).clone();
    other.name = "Other".to_string();
    fork.register_schema(other).expect("registers on the fork");
    assert!(fork.registry.schemas.read().contains_key("Other"));
    assert!(!template.registry.schemas.read().contains_key("Other"));
}

#[test]
fn registering_a_trait_makes_no_instance_in_any_record() {
    let kernel = kernel_with_program();
    assert!(kernel.registry.trait_definitions.read().contains_key("NoteView"));
    assert_eq!(kernel.records.state_count(), 0, "registering a trait makes no instance");
    assert!(kernel.host_turn(None).get_state("NoteView", None).is_none());
}

fn held_id(kernel: &RuntimeKernel) -> String {
    kernel.host_turn(None).get_state("NoteView", None).expect("the instance is held").entity_id.expect("an instance is held by its row")
}

#[test]
fn a_session_instance_key_holds_no_session_separator() {
    let kernel = kernel_with_program();
    {
        let _ana = kernel.enter_session("ana");
        kernel.host_turn(Some("ana")).create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the instance is made");
        let id = held_id(&kernel);
        assert!(!id.contains(SESSION_SEPARATOR), "the session is part of the instance's key: {id:?}");
        assert_eq!(id, RUNTIME_SINGLETON);
    }
    kernel.program_turn().create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the program's instance is made");
    assert_eq!(held_id(&kernel), RUNTIME_SINGLETON, "control: the program's instance is keyed by its row too");
    assert_eq!(kernel.records.state_count(), 2, "control: the two sessions' instances are two instances");
}

#[test]
fn a_fork_holds_its_own_records_and_none_of_the_templates_instances() {
    let template = kernel_with_program();
    template.program_turn().create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the instance is made");
    assert_eq!(template.records.state_count(), 1, "control: the template holds an instance");
    let fork = fork_of(&template);
    assert_eq!(fork.records.state_count(), 0, "the fork starts with the template's instances");
    assert!(fork.host_turn(None).get_state("NoteView", None).is_none());
    fork.program_turn().create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the fork's instance is made");
    assert_eq!(template.records.state_count(), 1, "the fork's instance went into the template's records");
}

#[test]
fn the_evaluator_for_a_trait_reads_the_registrys_definition() {
    let kernel = kernel_with_program();
    let registry = kernel.registry.trait_definitions.read()["NoteView"].clone();
    let (_, definition) = kernel.evaluator_for("NoteView").expect("the registry knows the trait");
    assert!(Arc::ptr_eq(&registry, &definition), "the step reads the one definition, not a copy");
}

#[test]
fn control_the_evaluator_for_an_unregistered_trait_names_it() {
    let error = kernel_with_program().evaluator_for("Elsewhere").expect_err("no such trait");
    assert!(error.to_string().contains("Elsewhere"));
}

#[test]
fn control_two_kernels_registering_the_same_program_hold_their_own_definitions() {
    let (first, second) = (kernel_with_program(), kernel_with_program());
    let ours = first.registry.trait_definitions.read()["NoteView"].clone();
    let theirs = second.registry.trait_definitions.read()["NoteView"].clone();
    assert!(!Arc::ptr_eq(&ours, &theirs));
}

#[test]
fn the_registered_program_is_the_kernels_own_copy() {
    let kernel = kernel_with_program();
    let first = kernel.registered_schema("Notes").expect("registered");
    let held = kernel.registry.schemas.read()["Notes"].clone();
    assert!(Arc::ptr_eq(&first, &held));
}

#[test]
fn control_an_unregistered_program_is_none() {
    assert!(kernel_with_program().registered_schema("Elsewhere").is_none());
}

#[test]
fn a_registered_inline_trait_is_the_schemas_own_body_shared_with_the_registry() {
    let kernel = kernel_with_program();
    let schemas = kernel.registry.schemas.read();
    let orbital_core_base::schema::TraitReference::Inline(in_schema) = &schemas["Notes"].orbitals[0].traits[0] else {
        panic!("the fixture trait is inline");
    };
    let registry = kernel.registry.trait_definitions.read()["NoteView"].clone();
    assert!(Arc::ptr_eq(in_schema, &registry), "the schema and the registry must share one body");
}

#[test]
fn a_fork_shares_the_registered_entity_definitions() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let ours = template.registry.entity_definitions.read()["Note"].clone();
    let theirs = fork.registry.entity_definitions.read()["Note"].clone();
    assert!(Arc::ptr_eq(&ours, &theirs), "the fork must share the entity definition, not copy it");
}

#[test]
fn control_two_kernels_registering_the_same_program_hold_their_own_entity_definitions() {
    let (first, second) = (kernel_with_program(), kernel_with_program());
    let ours = first.registry.entity_definitions.read()["Note"].clone();
    let theirs = second.registry.entity_definitions.read()["Note"].clone();
    assert!(!Arc::ptr_eq(&ours, &theirs));
}
