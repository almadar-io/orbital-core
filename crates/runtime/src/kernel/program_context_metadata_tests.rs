use orbital_core_base::json_value::from_json_value;
use super::*;
use serde_json::json;

#[test]
fn program_context_and_its_session_fork_exclude_app_credential_catalog_and_schemas() {
    let schema = |name: &str| -> OrbitalSchema {
        from_json_value(&json!({"name":name,"typeContractVersion": 1, "orbitals":[{"name":name,"entity":{"name":name,"persistence":"runtime","fields":[]},"traits":[{
            "name":name,"config":{"apiKey":{"type":"secret","default":format!("{name}_CREDENTIAL")}},
            "stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[{"from":"idle","to":"idle","event":"CHECK","effects":[["credential-status","@config.apiKey",{"emit":{"success":"OK"}}]]}]}
        }]}]})).unwrap()
    };
    let source =
        || Arc::new(crate::entity_source::InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let parent = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        source(),
        KernelConfig::new(crate::support::SCHEDULER),
    );
    parent.register_schema(schema("App")).unwrap();
    parent.set_managed_program(&serde_json::to_value(schema("Managed")).unwrap());
    assert_eq!(parent.program_credentials().len(), 2);
    let child = parent
        .program_context(source(), KernelConfig::new(crate::support::SCHEDULER), schema("Control"))
        .unwrap();
    let credentials = child.program_credentials();
    assert_eq!(credentials.len(), 1);
    assert_eq!(credentials[0].env_var, "Control_CREDENTIAL");
    assert!(!child.program().schemas.contains_key("App"));
    assert!(child.grants.managed_credentials.read().is_empty());
    assert!(child.program().entity_policies.contains_key("App"));
    let fork = child
        .fork_session(source(), KernelConfig::new(crate::support::SCHEDULER))
        .unwrap();
    let credentials = fork.program_credentials();
    assert_eq!(credentials.len(), 1);
    assert_eq!(credentials[0].env_var, "Control_CREDENTIAL");
    assert!(fork.program().entity_policies.contains_key("App"));
    assert!(!fork.program().schemas.contains_key("App"));
    assert_eq!(parent.program_credentials().len(), 2);
}
