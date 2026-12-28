    use super::{GuestSession, KernelConfig, Mounter, Navigation, Opened, RuntimeEnvironment, RuntimeKernel};
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::json_value::from_json_value;
    use std::sync::Arc;

    /// A program of one page whose one mounted trait declares `state`.
    fn program(state: serde_json::Value) -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&serde_json::json!({ "name": "g", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "stateMachine": { "states": [state], "transitions": [] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "T" }] }]
        }] }))
        .expect("schema")
    }

    /// `program/navigate { remount }` of [`program`]'s page: the failure it answers.
    fn remounted(state: serde_json::Value) -> (Option<String>, Option<String>) {
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        guest.register_schema(program(state)).expect("registered");
        let initial = guest.get_initial_state("T");
        let session = GuestSession::fresh(Arc::clone(&guest), Arc::new(InMemoryEntityCache::new()), None);
        session.route.write().mounted.insert("T".to_string());
        let navigation = Navigation {
            session,
            handle: "guest-1".to_string(),
            route: "/".to_string(),
            rows: None,
            remount: true,
            mount: false,
            crumb: None,
            now: None,
            asked: None,
        };
        let refused = match navigation.opened(Mounter::Kernel(guest)) {
            Ok(Opened::Answer(_) | Opened::Judging(_) | Opened::Mounting { .. }) => None,
            Err(failure) => Some(failure.error),
        };
        (initial, refused)
    }

    #[test]
    fn a_program_whose_trait_marks_no_initial_state_is_refused_at_load() {
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        let refused = guest.register_schema(program(serde_json::json!({ "name": "idle" })));
        assert!(
            matches!(&refused, Err(crate::kernel::KernelError::LoadRefused(refusal)) if refusal.findings.iter().any(|finding| finding.code == "ORB_LOAD_NO_INITIAL_STATE")),
            "{refused:?}"
        );
    }

    #[test]
    fn control_a_remount_of_a_trait_with_an_initial_state_navigates() {
        let (initial, refused) = remounted(serde_json::json!({ "name": "idle", "isInitial": true }));
        assert_eq!(initial.as_deref(), Some("idle"));
        assert_eq!(refused, None);
    }
