    use super::{passed_grants, withhold_grants, GuestWithhold};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::os_grants::OsGrants;
    use serde_json::json;

    fn grants(j: serde_json::Value) -> OsGrants {
        from_json_value(&j).expect("os grants")
    }

    #[test]
    fn withholding_listen_drops_only_the_listen_kind_and_keeps_other_net_targets() {
        let mut held = grants(
            json!({ "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }, { "target": "api.example:443", "kinds": ["tcp"] }, { "target": "127.0.0.1:8080", "kinds": ["tcp", "listen"] }], "sys": ["self-signal"] }),
        );
        withhold_grants(&mut held, &[GuestWithhold::Listen]);
        assert_eq!(
            held,
            grants(
                json!({ "net": [{ "target": "api.example:443", "kinds": ["tcp"] }, { "target": "127.0.0.1:8080", "kinds": ["tcp"] }], "sys": ["self-signal"] })
            )
        );
    }

    #[test]
    fn withholding_self_signal_drops_only_that_sys_kind() {
        let mut held = grants(
            json!({ "sys": ["self-signal", "cpu"], "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }] }),
        );
        withhold_grants(&mut held, &[GuestWithhold::SelfSignal]);
        assert_eq!(
            held,
            grants(
                json!({ "sys": ["cpu"], "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }] })
            )
        );
    }

    #[test]
    fn control_withholding_nothing_keeps_every_grant() {
        let before = grants(
            json!({ "sys": ["self-signal"], "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }] }),
        );
        let mut held = before.clone();
        withhold_grants(&mut held, &[]);
        assert_eq!(held, before);
    }
    #[test]
    fn an_anchored_exec_entry_in_a_passed_record_is_read_as_a_headers_anchored_entry() {
        let passed = passed_grants(Some(&from_json_value::<super::Value>(&json!({ "exec": ["rm", { "anchor": "exe" }] })).unwrap())).unwrap();
        assert_eq!(passed, grants(json!({ "exec": ["rm"], "anchored": { "exec": [{ "anchor": "exe" }] } })));
    }

    #[test]
    fn a_passed_anchored_entry_the_opener_does_not_hold_is_not_covered() {
        let held = grants(json!({ "anchored": { "exec": [{ "anchor": "exe" }] } }));
        let wanted = grants(json!({ "anchored": { "exec": [{ "anchor": "cwd", "path": "bin/tool" }] } }));
        assert!(orbital_core_base::os_grants::covers(&held, &wanted).is_err());
        assert!(orbital_core_base::os_grants::covers(&held, &grants(json!({ "anchored": { "exec": [{ "anchor": "exe" }] } }))).is_ok());
    }

    fn client_role_grants(held: serde_json::Value, declared: serde_json::Value) -> serde_json::Value {
        let opener: super::OrbitalSchema = from_json_value(&json!({
            "name": "Opener", "typeContractVersion": 1, "osGrants": held,
            "orbitals": [{ "name": "Main", "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string" }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "role": "client", "mount": false, "clientId": "tab" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [] }
                ] } }] }]
        }))
        .expect("the opener");
        let kernel = super::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            std::sync::Arc::new(super::InMemoryEntityCache::new()),
            crate::config::KernelConfig::default(),
        );
        kernel.register_schema(opener).expect("registers");
        let program: super::Value = from_json_value(&json!({ "program": {
            "name": "Guest", "typeContractVersion": 1, "osGrants": declared,
            "orbitals": [{ "name": "Face", "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Show", "linkedEntity": "Card", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }]
        } }))
        .expect("the payload");
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).expect("GO");
        let row = serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).expect("the row");
        let guest = row["guest"].as_str().and_then(|handle| kernel.guest_kernel(handle)).unwrap_or_else(|| panic!("the guest opened: {row}"));
        serde_json::to_value(guest.os_grants()).expect("grants")
    }

    #[test]
    fn c66_a_client_role_guest_holds_no_grant_its_opener_lacks() {
        let held = json!({ "fs": [{ "glob": "/a/**", "modes": ["read"] }] });
        let guest = client_role_grants(held, json!({ "exec": ["rm"], "fs": [{ "glob": "/a/**", "modes": ["read", "write"] }] }));
        assert_eq!(grants(guest), grants(json!({ "fs": [{ "glob": "/a/**", "modes": ["read"] }] })));
    }

    #[test]
    fn control_c66_covered_grants_pass() {
        let held = json!({ "exec": ["rm"] });
        assert_eq!(grants(client_role_grants(held.clone(), held.clone())), grants(held));
    }

    #[test]
    fn c66_a_client_orbital_gets_only_its_own_grants() {
        let schema: super::OrbitalSchema = from_json_value(&json!({
            "name": "Guest", "typeContractVersion": 1,
            "orbitals": [{ "name": "Face", "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] }]
        }))
        .expect("the guest");
        let client_kernel: super::Value = from_json_value(&json!({
            "name": "client-kernel", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
            "orbitals": [{ "name": "ClientKernelOrbital", "osGrants": { "env": ["OWN"] }, "traits": [] }]
        }))
        .expect("the client kernel");
        let kernel = orbital_core_base::schema::DispatchKernel { trait_name: "ClientKernel".into(), mount: vec!["ClientKernel".into()] };
        let client = super::split_client_program(&schema, Some(&(kernel, Some(client_kernel))), None).unwrap_or_else(|refused| panic!("{}", refused.error));
        let client = super::value_to_json(&client);
        let joined = client["orbitals"].as_array().and_then(|all| all.iter().find(|o| o["name"] == "ClientKernelOrbital")).expect("joined");
        assert_eq!(grants(joined["osGrants"].clone()), grants(json!({ "env": ["OWN"] })));
    }

    #[test]
    fn control_a_plain_command_named_exe_stays_a_command() {
        let passed = passed_grants(Some(&from_json_value::<super::Value>(&json!({ "exec": ["exe"] })).unwrap())).unwrap();
        assert_eq!(passed, grants(json!({ "exec": ["exe"] })));
    }
