    use super::{parse_open_program, GuestLazy, GuestPrepare, LazyFrom};
    use crate::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;
    use orbital_core_base::sync::Mutex;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    struct AskedHosting(Mutex<Vec<bool>>);

    impl GuestHosting for AskedHosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            unreachable!("a lazy read opens no guest")
        }

        fn lazy_program(&self, _: &str, _: &str, split_pages: bool) -> Result<OrbitalSchema, crate::effects::executor::SubstrateFailure> {
            self.0.lock().push(split_pages);
            Ok(from_json_value(&json!({ "name": "Late", "orbitals": [] })).expect("program"))
        }
    }

    fn asked_for(source: serde_json::Value) -> Vec<bool> {
        let home = json!({ "name": "Home", "entity": { "name": "HomeState", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] });
        let value: Value = from_json_value(&json!({ "name": "Site", "orbitals": [home], "lazySource": source })).expect("value");
        let (_, _, behavior) = parse_open_program(&value).expect("parses");
        let (behavior, split_pages) = behavior.expect("names a behavior");
        let hosting = Arc::new(AskedHosting(Mutex::new(Vec::new())));
        let lazy = GuestLazy::new(
            LazyFrom::Behavior(hosting.clone(), behavior, split_pages),
            GuestPrepare { mock: false, apply_grants: false, keep_declared: false, live: true, opener_held: None, opener_egress: None, granted: None, withhold: Vec::new() },
        );
        lazy.program("lazy/Late.orb").expect("reads");
        let asked = hosting.0.lock().clone();
        asked
    }

    #[test]
    fn a_split_lazy_source_reads_its_pages_split() {
        assert_eq!(asked_for(json!({ "behavior": "pkg/site", "splitPages": true })), vec![true]);
    }

    #[test]
    fn control_a_lazy_source_without_split_pages_reads_its_pages_whole() {
        assert_eq!(asked_for(json!({ "behavior": "pkg/site" })), vec![false]);
    }
