use orbital_core_base::json_value::from_json_value;
use super::*;

fn kernel_with_program() -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(crate::entity_source::InMemoryEntityCache::new()),
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(program_of("Notes", "NoteView")).expect("registers");
    kernel
}

fn program_of(program: &str, trait_name: &str) -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": program,
        "typeContractVersion": 1, "orbitals": [{
            "name": "NotesOrbital",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
            "traits": [{
                "name": trait_name, "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "INIT" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
                }
            }],
            "pages": []
        }]
    })))
    .expect("schema")
}

fn fork_of(kernel: &RuntimeKernel) -> Arc<RuntimeKernel> {
    kernel
        .fork_session(
            Arc::new(crate::entity_source::InMemoryEntityCache::new()),
            KernelConfig::new(crate::support::SCHEDULER),
        )
        .expect("forks")
}

#[test]
fn a_fork_shares_the_registered_program() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let (ours, theirs) = (template.program().schemas.clone(), fork.program().schemas.clone());
    assert!(
        Arc::ptr_eq(&ours["Notes"], &theirs["Notes"]),
        "the fork must share the program, not copy it"
    );
}

// EXEC-BOUND-8: which process owns a trait is derived once, at the program's load; a fork reads that same table.
#[test]
fn a_fork_shares_the_owner_classes_its_template_derived() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    assert!(
        Arc::ptr_eq(&template.program().owner_classes, &fork.program().owner_classes),
        "the fork must read the owner classes derived at registration, not derive them again"
    );
}

#[test]
fn a_fork_shares_the_registered_trait_definitions() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let ours = template.program().trait_definitions["NoteView"].clone();
    let theirs = fork.program().trait_definitions["NoteView"].clone();
    assert!(
        Arc::ptr_eq(&ours, &theirs),
        "the fork's state machine must share the definition, not copy it"
    );
}

#[test]
fn control_a_program_registered_on_a_fork_stays_on_that_fork() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    fork.register_schema(program_of("Other", "OtherView")).expect("registers on the fork");
    assert!(fork.program().schemas.contains_key("Other"));
    assert!(!template.program().schemas.contains_key("Other"));
}

#[test]
fn a_fork_refuses_a_program_declaring_a_trait_its_shared_program_declares() {
    let fork = fork_of(&kernel_with_program());
    let refused = fork.register_schema(program_of("Other", "NoteView")).expect_err("one trait name, two programs");
    assert!(refused.to_string().contains("already declared by program 'Notes'"), "{refused}");
    assert!(!fork.program().schemas.contains_key("Other"));
}

fn with_note(program: &str, trait_name: &str, id: &str, title: &str) -> OrbitalSchema {
    let mut schema = program_of(program, trait_name);
    let EntityRef::Inline(note) = &mut schema.orbitals[0].entity else { panic!("an inline entity") };
    note.id = Some(id.to_string());
    note.fields[1].name = Some(title.to_string());
    schema
}

#[test]
fn two_programs_declare_one_entity_alike_whatever_node_ids_their_files_gave_it() {
    let kernel = kernel_with_program();
    kernel.register_schema(with_note("English", "EnglishView", "ent_EN", "title")).expect("one entity, written in two files");
}

fn with_parent(program: &str, trait_name: &str, target: &str, target_id: Option<&str>) -> OrbitalSchema {
    let mut schema = with_note(program, trait_name, &format!("ent_{program}"), "title");
    let EntityRef::Inline(note) = &mut schema.orbitals[0].entity else { panic!("an inline entity") };
    note.fields[1].relation = Some(
        from_json_value(&serde_json::json!({ "entity": target, "entityId": target_id })).expect("a relation"),
    );
    schema
}

#[test]
fn a_relation_to_one_target_is_one_declaration_whatever_id_each_file_gave_the_target() {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(crate::entity_source::InMemoryEntityCache::new()),
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(with_parent("Arabic", "ArabicView", "Note", Some("ent_A"))).expect("registers");
    kernel.register_schema(with_parent("English", "EnglishView", "Note", Some("ent_B"))).expect("another file's id");
    kernel.register_schema(with_parent("Lazy", "LazyView", "Note", None)).expect("a copy whose target was not stamped");
}

#[test]
fn control_a_relation_to_another_target_is_refused() {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(crate::entity_source::InMemoryEntityCache::new()),
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(with_parent("Arabic", "ArabicView", "Note", Some("ent_A"))).expect("registers");
    let refused = kernel.register_schema(with_parent("English", "EnglishView", "Person", Some("ent_A"))).expect_err("another target");
    assert!(refused.to_string().contains("entity `Note` differs from the one program 'Arabic' declares"), "{refused}");
}

#[test]
fn control_an_entity_declared_otherwise_by_another_program_is_refused() {
    let refused = kernel_with_program().register_schema(with_note("English", "EnglishView", "ent_EN", "heading")).expect_err("two shapes of one entity");
    assert!(refused.to_string().contains("entity `Note` differs from the one program 'Notes' declares"), "{refused}");
}

#[test]
fn registering_a_trait_makes_no_instance_in_any_record() {
    let kernel = kernel_with_program();
    assert!(kernel.program().trait_definitions.contains_key("NoteView"));
    assert_eq!(kernel.records.state_count(), 0, "registering a trait makes no instance");
    assert!(kernel.program_turn().get_state("NoteView", None).is_none());
}

fn held_id(kernel: &RuntimeKernel, session: Option<&str>) -> String {
    kernel.host_turn(session).get_state("NoteView", None).expect("the instance is held").entity_id.expect("an instance is held by its row")
}

#[test]
fn a_session_instance_key_holds_no_session_separator() {
    let kernel = kernel_with_program();
    {
        let ana = kernel.host_turn(Some("ana"));
        ana.create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the instance is made");
        let id = held_id(&kernel, Some("ana"));
        assert!(!id.contains(SESSION_SEPARATOR), "the session is part of the instance's key: {id:?}");
        assert_eq!(id, RUNTIME_SINGLETON);
    }
    kernel.program_turn().create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the program's instance is made");
    assert_eq!(held_id(&kernel, None), RUNTIME_SINGLETON, "control: the program's instance is keyed by its row too");
    assert_eq!(kernel.records.state_count(), 2, "control: the two sessions' instances are two instances");
}

#[test]
fn a_fork_holds_its_own_records_and_none_of_the_templates_instances() {
    let template = kernel_with_program();
    template.program_turn().create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the instance is made");
    assert_eq!(template.records.state_count(), 1, "control: the template holds an instance");
    let fork = fork_of(&template);
    assert_eq!(fork.records.state_count(), 0, "the fork starts with the template's instances");
    assert!(fork.program_turn().get_state("NoteView", None).is_none());
    fork.program_turn().create_instance("NoteView", RUNTIME_SINGLETON, 0).expect("the fork's instance is made");
    assert_eq!(template.records.state_count(), 1, "the fork's instance went into the template's records");
}

#[test]
fn the_evaluator_for_a_trait_reads_the_registrys_definition() {
    let kernel = kernel_with_program();
    let registry = kernel.program().trait_definitions["NoteView"].clone();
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
    let ours = first.program().trait_definitions["NoteView"].clone();
    let theirs = second.program().trait_definitions["NoteView"].clone();
    assert!(!Arc::ptr_eq(&ours, &theirs));
}

#[test]
fn the_registered_program_is_the_kernels_own_copy() {
    let kernel = kernel_with_program();
    let first = kernel.registered_schema("Notes").expect("registered");
    let held = kernel.program().schemas["Notes"].clone();
    assert!(Arc::ptr_eq(&first, &held));
}

#[test]
fn control_an_unregistered_program_is_none() {
    assert!(kernel_with_program().registered_schema("Elsewhere").is_none());
}

#[test]
fn a_registered_inline_trait_is_the_schemas_own_body_shared_with_the_registry() {
    let kernel = kernel_with_program();
    let registered = kernel.program();
    let schemas = &registered.schemas;
    let orbital_core_base::schema::TraitReference::Inline(in_schema) = &schemas["Notes"].orbitals[0].traits[0] else {
        panic!("the fixture trait is inline");
    };
    let registry = registered.trait_definitions["NoteView"].clone();
    assert!(Arc::ptr_eq(in_schema, &registry), "the schema and the registry must share one body");
}

#[test]
fn a_fork_shares_the_registered_entity_definitions() {
    let template = kernel_with_program();
    let fork = fork_of(&template);
    let ours = template.program().entity_definitions["Note"].clone();
    let theirs = fork.program().entity_definitions["Note"].clone();
    assert!(Arc::ptr_eq(&ours, &theirs), "the fork must share the entity definition, not copy it");
}

#[test]
fn control_two_kernels_registering_the_same_program_hold_their_own_entity_definitions() {
    let (first, second) = (kernel_with_program(), kernel_with_program());
    let ours = first.program().entity_definitions["Note"].clone();
    let theirs = second.program().entity_definitions["Note"].clone();
    assert!(!Arc::ptr_eq(&ours, &theirs));
}
