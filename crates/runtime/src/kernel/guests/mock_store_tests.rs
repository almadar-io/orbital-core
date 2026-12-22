    use super::GuestPrepare;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;
    use serde_json::json;

    /// A program whose rows are bound to a `Rows` driver orbital whose `host` knob reads `env STORE_ADDRESS`.
    fn store_bound(entity_level: bool) -> OrbitalSchema {
        let driver_config = json!({ "host": { "type": "string", "default": { "$env": "STORE_ADDRESS" } } });
        let mut diary = json!({
            "name": "Diary",
            "entity": { "name": "Note", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Notes", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
        });
        let mut program = json!({
            "name": "Guest",
            "orbitals": [
                diary.clone(),
                {
                    "name": "Rows",
                    "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun", "config": driver_config, "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
                }
            ]
        });
        if entity_level {
            diary["entity"]["store"] = json!("Rows");
            program["orbitals"][0] = diary;
        } else {
            program["store"] = json!("Rows");
        }
        from_json_value(&program).unwrap()
    }

    fn prepare(mock: bool) -> GuestPrepare {
        GuestPrepare { mock, apply_grants: true, keep_declared: false, live: !mock, opener_held: None, opener_egress: None, granted: None, withhold: Vec::new() }
    }

    fn env_findings(schema: &OrbitalSchema) -> Vec<String> {
        orbital_core_base::os_grants::config_env_findings(schema).into_iter().map(|f| format!("{} {}", f.code, f.variable)).collect()
    }

    /// G-CROSS-1205: a mocked guest keeps every row in its own store, so the orbitals its rows were bound to are not
    /// opened, and their env knobs need no grant the guest never holds.
    #[test]
    fn a_mocked_guest_opens_without_its_store_driver_orbitals_so_their_env_knobs_need_no_grant() {
        for entity_level in [false, true] {
            let mut schema = store_bound(entity_level);
            prepare(true).apply(&mut schema);
            assert!(schema.orbitals.iter().all(|o| o.name != "Rows"), "entity-level {entity_level}: the driver orbital is gone");
            assert!(schema.orbitals.iter().any(|o| o.name == "Diary"), "entity-level {entity_level}: the app's own orbital stays");
            assert_eq!(env_findings(&schema), Vec::<String>::new(), "entity-level {entity_level}");
        }
    }

    #[test]
    fn control_a_live_guest_keeps_its_store_driver_and_its_env_knob_still_needs_the_grant() {
        let mut schema = store_bound(false);
        prepare(false).apply(&mut schema);
        assert!(schema.orbitals.iter().any(|o| o.name == "Rows"));
        assert_eq!(env_findings(&schema), vec!["ORB_CONFIG_ENV_UNGRANTED STORE_ADDRESS".to_string()]);
    }
