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

    #[test]
    fn control_a_plain_command_named_exe_stays_a_command() {
        let passed = passed_grants(Some(&from_json_value::<super::Value>(&json!({ "exec": ["exe"] })).unwrap())).unwrap();
        assert_eq!(passed, grants(json!({ "exec": ["exe"] })));
    }
