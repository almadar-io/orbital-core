    use super::{program_payload, KernelConfig, RuntimeEnvironment, RuntimeKernel, Value};
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::json_value::from_json_value;
    use std::sync::Arc;

    fn args(sidecar: serde_json::Value) -> Vec<Value> {
        let value = |json: serde_json::Value| from_json_value::<Value>(&json).expect("a value");
        vec![value(serde_json::json!("T.GO")), value(serde_json::json!({ "_awaitingInit": sidecar })), value(serde_json::json!({ "guest": "guest-1" }))]
    }

    #[test]
    fn a_guest_dispatch_whose_awaiting_sidecar_is_malformed_fails_and_is_not_run() {
        let kernel = || RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
        let (opener, guest) = (kernel(), kernel());
        let session = super::GuestSession::fresh(guest, Arc::new(InMemoryEntityCache::new()), None);
        opener.guests.write().insert("guest-1".to_string(), session);
        for sidecar in [serde_json::json!("T"), serde_json::json!(["T", 1])] {
            let args = args(sidecar);
            let handle = from_json_value::<Value>(&serde_json::json!("guest-1")).expect("a handle");
            let refused = opener.program_turn().dispatch_guest(&args, &handle).expect_err("a malformed sidecar fails the dispatch");
            assert_eq!(refused.error, "program/dispatch: `_awaitingInit` is a list of trait names");
        }
    }

    #[test]
    fn control_a_guest_dispatch_whose_awaiting_sidecar_lists_trait_names_is_taken() {
        let payload = program_payload(&args(serde_json::json!(["T"]))).expect("a client's mount");
        assert!(payload.get_path("_awaitingInit").is_some());
    }
