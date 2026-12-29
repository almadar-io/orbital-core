#[cfg(not(feature = "std"))]
use orbital_core_base::json_value::from_json_str;
use std::prelude::v1::*;
#[allow(unused_imports)]
use crate::language_loader::install_language_bundle;
#[allow(unused_imports)]
use crate::language_loader::load_operator_data;
#[allow(unused_imports)]
use crate::language_loader::operator_data;
#[allow(unused_imports)]
use crate::language_loader::operator_data_after_preflight;
#[allow(unused_imports)]
use crate::language_loader::preflight;
#[allow(unused_imports)]
use orbital_core_base::language_data::*;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::behavior_packages::discover;
    use serde_json::json;

    use crate::language_loader::{load_operator_data_for, parse_language_bundle};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "orb-language-data-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PROTOCOLS: &str = r#"[{"name":"route","address":null,"viewer":true,"grant":null,"side":"client"}]"#;

    fn install_core(root: &Path, version: &str, language: &str) -> PathBuf {
        let dir = root.join("node_modules/@almadar/core");
        fs::create_dir_all(dir.join("dist/patterns")).unwrap();
        fs::write(
            dir.join("package.json"),
            json!({
                "name": "@almadar/core",
                "version": version,
                "orbLanguage": {
                    "version": language,
                    "patterns": "dist/patterns/patterns-registry.json",
                    "componentMapping": "dist/patterns/component-mapping.json",
                    "eventContracts": "dist/patterns/event-contracts.json",
                    "services": "dist/patterns/services-registry.json",
                    "bindingRules": "dist/language/binding-rules.json",
                    "programTypes": "dist/language/program-types.json",
                    "protocols": "dist/language/protocols.json",
                    "themes": "themes"
                }
            })
            .to_string(),
        )
        .unwrap();
        for (file, body) in [
            ("patterns-registry.json", r#"{"patterns":{"p":{}}}"#),
            ("component-mapping.json", r#"{"mappings":{}}"#),
            ("event-contracts.json", r#"{"contracts":{}}"#),
            ("services-registry.json", r#"{"services":{}}"#),
        ] {
            fs::write(dir.join("dist/patterns").join(file), body).unwrap();
        }
        fs::create_dir_all(dir.join("dist/language")).unwrap();
        fs::write(
            dir.join("dist/language/binding-rules.json"),
            r#"{"guard":{"allowed":["zz"]}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("dist/language/program-types.json"),
            r#"{"OrbitalValue":{"type":"object","properties":{"behavior":{"type":"string","required":true}}}}"#,
        )
        .unwrap();
        fs::write(dir.join("dist/language/protocols.json"), PROTOCOLS).unwrap();
        fs::create_dir_all(dir.join("themes")).unwrap();
        fs::write(
            dir.join("themes/zz-theme.json"),
            r#"{"name":"zz-theme","tokens":{}}"#,
        )
        .unwrap();
        dir
    }

    #[test]
    fn installed_core_resolves_and_reads_all_four_files() {
        let tmp = Tmp::new("ok");
        install_core(&tmp.0, "10.1.0", "1.9.0");
        let data = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap();
        assert_eq!(data.core_version, "10.1.0");
        assert!(data.patterns.contains("\"p\""));
        assert!(data.component_mapping.contains("mappings"));
        assert!(data.event_contracts.contains("contracts"));
        assert!(data.services.contains("services"));
        assert!(data.binding_rules.contains("\"zz\""));
        assert!(data.program_types.contains("OrbitalValue"));
        assert_eq!(data.protocols, PROTOCOLS);
        assert_eq!(data.themes.len(), 1);
        assert!(data.themes[0].contains("zz-theme"));
    }

    #[test]
    fn edge_a_core_without_program_types_or_with_a_malformed_table_is_invalid() {
        let tmp = Tmp::new("no-program-types");
        let dir = install_core(&tmp.0, "10.1.0", "1.9.0");
        fs::write(
            dir.join("dist/language/program-types.json"),
            r#"{"OrbitalValue":{"type":"nonsense"}}"#,
        )
        .unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        assert!(err.to_string().contains("OrbitalValue"), "{err}");
        fs::remove_file(dir.join("dist/language/program-types.json")).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
    }

    #[test]
    fn edge_a_core_without_protocols_or_with_a_malformed_table_is_invalid() {
        let tmp = Tmp::new("no-protocols");
        let dir = install_core(&tmp.0, "10.1.0", "1.9.0");
        fs::write(dir.join("dist/language/protocols.json"), "[]").unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        assert!(err.to_string().contains("no rows"), "{err}");
        fs::remove_file(dir.join("dist/language/protocols.json")).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        assert!(err.to_string().contains("protocols"), "{err}");

        let manifest = dir.join("package.json");
        let mut declared: Value = orbital_core_base::json_value::from_json_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        declared["orbLanguage"].as_object_mut().unwrap().remove("protocols");
        fs::write(&manifest, declared.to_string()).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert!(err.to_string().contains("orbLanguage.protocols"), "{err}");
    }

    #[test]
    fn edge_a_core_without_binding_rules_is_invalid_naming_the_key() {
        let tmp = Tmp::new("no-binding-rules");
        let dir = install_core(&tmp.0, "10.1.0", "1.9.0");
        fs::remove_file(dir.join("dist/language/binding-rules.json")).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
    }

    #[test]
    fn edge_a_theme_directory_without_presets_is_invalid() {
        let tmp = Tmp::new("no-themes");
        let dir = install_core(&tmp.0, "10.1.0", "1.9.0");
        fs::remove_file(dir.join("themes/zz-theme.json")).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        assert!(err.to_string().contains("no `.json` files"), "{err}");
    }

    #[test]
    fn resolves_from_a_nested_start_dir_by_walking_up() {
        let tmp = Tmp::new("walk");
        install_core(&tmp.0, "10.1.0", "1.9.0");
        let nested = tmp.0.join("a/b/c");
        fs::create_dir_all(&nested).unwrap();
        assert!(load_language_data(&nested, &tmp.0.join("store")).is_ok());
    }

    #[test]
    fn user_store_is_the_last_rung() {
        let tmp = Tmp::new("store");
        let store = tmp.0.join("store");
        install_core(&store, "9.0.0", "1.9.0");
        let project = tmp.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let data = load_language_data(&project, &store).unwrap();
        assert_eq!(data.core_version, "9.0.0");
        install_core(&project, "10.0.0", "1.9.0");
        let data = load_language_data(&project, &store).unwrap();
        assert_eq!(
            data.core_version, "10.0.0",
            "project copy shadows the store"
        );
    }

    #[test]
    fn missing_core_is_not_installed_with_the_install_hint() {
        let tmp = Tmp::new("missing");
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(
            err,
            LanguageDataError::NotInstalled {
                package: CORE_PACKAGE
            }
        );
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_NOT_INSTALLED");
        assert!(err.needs_install());
        let msg = err.to_string();
        assert!(msg.contains("@almadar/core is not installed"), "{msg}");
        assert!(msg.contains("run `orb update`"), "{msg}");
    }

    #[test]
    fn a_core_from_before_declared_lambda_indexes_is_incompatible_naming_both() {
        let tmp = Tmp::new("before-index");
        install_core(&tmp.0, "11.5.1", "1.6.0");
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        let msg = err.to_string();
        assert!(msg.contains("1.6.0") && msg.contains(LANGUAGE_READS), "{msg}");
    }

    #[test]
    fn control_a_core_at_the_language_this_kernel_reads_loads() {
        let tmp = Tmp::new("at-index");
        install_core(&tmp.0, "11.6.0", "1.7.0");
        assert!(load_language_data(&tmp.0, &tmp.0.join("store")).map(|_| ()).map_err(|e| e.code()) != Err("ORB_LANGUAGE_DATA_INCOMPATIBLE"));
    }

    #[test]
    fn a_core_at_language_two_is_read() {
        let tmp = Tmp::new("at-two");
        install_core(&tmp.0, "11.6.0", "2.0.0");
        assert_eq!(load_language_data(&tmp.0, &tmp.0.join("store")).unwrap().language, "2.0.0");
    }

    #[test]
    fn a_core_language_this_kernel_does_not_read_is_incompatible_naming_both() {
        let tmp = Tmp::new("range");
        install_core(&tmp.0, "10.1.0", "1.6.9");
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        assert!(!err.needs_install());
        let msg = err.to_string();
        assert!(
            msg.contains("@almadar/core@10.1.0") && msg.contains("1.6.9") && msg.contains(LANGUAGE_READS),
            "{msg}"
        );
    }

    #[test]
    fn control_the_core_language_never_depends_on_the_orb_release() {
        let tmp = Tmp::new("release-free");
        install_core(&tmp.0, "10.1.0", "1.7.0");
        let data = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap();
        assert_eq!(data.language, "1.7.0");
        assert_eq!(data.core_version, "10.1.0");
    }

    #[test]
    fn edge_a_core_that_still_declares_compiler_and_no_version_is_invalid_naming_the_version() {
        let tmp = Tmp::new("old-core");
        let dir = install_core(&tmp.0, "10.1.0", "1.9.0");
        let manifest = dir.join("package.json");
        let mut declared: Value = orbital_core_base::json_value::from_json_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        let block = declared["orbLanguage"].as_object_mut().unwrap();
        block.remove("version");
        block.insert("compiler".into(), json!(">=17.0.0"));
        fs::write(&manifest, declared.to_string()).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        assert!(err.to_string().contains("language version"), "{err}");
    }

    #[test]
    fn edge_missing_language_block_and_missing_data_file_are_invalid_not_empty() {
        let tmp = Tmp::new("invalid");
        let dir = install_core(&tmp.0, "10.1.0", "1.9.0");
        fs::remove_file(dir.join("dist/patterns/services-registry.json")).unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");

        fs::write(
            dir.join("package.json"),
            r#"{"name":"@almadar/core","version":"1.0.0","orb":{"compiler":">=1.0.0","language":{}}}"#,
        )
        .unwrap();
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert!(err.to_string().contains("orbLanguage"), "{err}");
    }

    #[test]
    fn edge_a_core_language_that_is_not_a_version_is_invalid() {
        let tmp = Tmp::new("badrange");
        install_core(&tmp.0, "10.1.0", "^1");
        let err = load_language_data(&tmp.0, &tmp.0.join("store")).unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
    }

    #[test]
    fn core_language_block_is_not_mistaken_for_a_behavior_package() {
        let tmp = Tmp::new("not-behavior");
        install_core(&tmp.0, "10.1.0", "1.9.0");
        let found =
            discover(&tmp.0, &tmp.0.join("store")).expect("core must not make discovery fail");
        assert!(
            found.is_empty(),
            "core is language data, not a behavior package: {found:?}"
        );
    }

    #[test]
    fn edge_a_malformed_behavior_block_still_errors_loudly() {
        let tmp = Tmp::new("malformed-behavior");
        let dir = tmp.0.join("node_modules/@x/broken");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{"name":"@x/broken","version":"1.0.0","orb":{"registry":"registry"}}"#,
        )
        .unwrap();
        assert!(discover(&tmp.0, &tmp.0.join("store")).is_err());
    }

    fn install_std(root: &Path, language: &str, table: &str) -> PathBuf {
        if !root.join("node_modules/@almadar/core").exists() {
            install_core(root, "10.1.0", "1.9.0");
        }
        let dir = root.join("node_modules/@almadar/std");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("package.json"),
            json!({
                "name": "@almadar/std",
                "version": "8.2.0",
                "orbLanguage": { "language": language, "operators": "canonical-operators.json" }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(dir.join("canonical-operators.json"), table).unwrap();
        dir
    }

    fn table(op: &str, category_targets: &str) -> String {
        let mut doc: Value = orbital_core_base::json_value::from_json_str(&format!(
            r#"{{"categories":{{"arithmetic":{{"description":"","target":["rust","ts"]}},"other":{{"description":"","target":{category_targets}}},"effect":{{"description":"","target":[]}}}},
                "operators":{{"+":{{"category":"arithmetic","minArity":2,"returnType":"number"}},"{op}":{{"category":"other","minArity":0,"returnType":"number"}},
                "emit":{{"category":"effect","minArity":1,"returnType":"void","busExcluded":["INIT","LOAD","$MOUNT"],"kernelProduced":["$PROC_DOWN","$SESSION_FREED"]}},
                "program/dispatch":{{"category":"effect","minArity":1,"returnType":"void","targetOptions":["orbital","targetTrait","event"]}}}}}}"#
        ))
        .unwrap();
        let operators = doc["operators"].as_object_mut().unwrap();
        for os in orbital_core_base::os::OsOp::ALL {
            operators.insert(os.name().to_string(), json!({"category": "effect", "minArity": 0, "maxArity": 1, "returnType": "void", "hasSideEffects": true}));
        }
        for (id, entry) in operators.values_mut().enumerate() {
            entry["opId"] = json!(id + 1);
        }
        doc.to_string()
    }

    #[test]
    fn an_operator_entry_this_orb_cannot_read_is_incompatible_naming_it_not_a_panic() {
        let tmp = Tmp::new("ops-unknown-kind");
        let newer = table("-", r#"["rust"]"#).replace(
            r#""minArity":0,"returnType":"number""#,
            r#""minArity":0,"returnType":{"kind":"zzNewerKind"}"#,
        );
        install_std(&tmp.0, "^1.9", &newer);
        let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        assert!(!err.needs_install());
        let msg = err.to_string();
        assert!(msg.contains("operator `-`") && msg.contains("@almadar/std@8.2.0"), "{msg}");

        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["std"]["operators"]["categories"]["other"] = json!({"target": ["rust"], "zzNewerField": {}});
        v["std"]["operators"]["categories"]["other"].as_object_mut().unwrap().remove("description");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        assert!(err.to_string().contains("category `other`"), "{err}");
    }

    fn table_with_option_since(since: Value) -> Value {
        let mut v: Value = orbital_core_base::json_value::from_json_str(&table("-", r#"["rust"]"#)).unwrap();
        v["operators"]["+"]["params"] = json!([
            {"name": "a", "type": "number"},
            {"name": "options", "type": {"kind": "object", "fields": {"key": "string", "emit": {"kind": "object", "fields": {"onMessage": "string"}}}}}
        ]);
        v["operators"]["+"]["optionSince"] = since;
        v
    }

    #[test]
    fn a_table_that_states_option_releases_loads_on_an_older_orb_and_records_the_running_release() {
        let tmp = Tmp::new("ops-since-ok");
        let table = table_with_option_since(json!({"options/key": "19.0.0", "options/emit/onMessage": "19.1.2"}));
        install_std(&tmp.0, "^1.9", &table.to_string());
        let data = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "18.0.5").unwrap();
        assert_eq!(data.running, "18.0.5");
        assert!(data.operators.contains("\"optionSince\""));

        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["std"]["operators"] = table;
        let (_, ops, _) = parse_language_bundle(&v.to_string(), "18.0.5").unwrap();
        assert_eq!(ops.running, "18.0.5");
    }

    #[test]
    fn an_option_since_that_is_not_a_release_or_not_a_declared_option_is_refused_naming_the_entry() {
        let tmp = Tmp::new("ops-since-bad");
        for (since, needle) in [
            (json!({"options/key": "19"}), "not a release version"),
            (json!({"options/key": "19.0.0-rc.1"}), "not a release version"),
            (json!({"options/missing": "19.0.0"}), "not an option the operator declares"),
            (json!({"options": "19.0.0"}), "not an option the operator declares"),
            (json!({"nothere/key": "19.0.0"}), "not an option the operator declares"),
            (json!({"options/key/deeper": "19.0.0"}), "not an option the operator declares"),
        ] {
            install_std(&tmp.0, "^1.9", &table_with_option_since(since.clone()).to_string());
            let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "19.0.0").unwrap_err();
            assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE", "{since}");
            let msg = err.to_string();
            assert!(msg.contains("operator `+`") && msg.contains(needle), "{since}: {msg}");
        }
    }

    #[test]
    fn a_table_without_the_bus_excluded_events_or_the_dispatch_target_options_is_refused() {
        for (op, field) in [("emit", "busExcluded"), ("emit", "kernelProduced"), ("program/dispatch", "targetOptions")] {
            let tmp = Tmp::new(&format!("ops-no-{field}"));
            let mut v: Value = orbital_core_base::json_value::from_json_str(&table("-", r#"["rust"]"#)).unwrap();
            v["operators"][op].as_object_mut().unwrap().remove(field);
            install_std(&tmp.0, "^1.9", &v.to_string());
            let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
            assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE", "{op}");
            let msg = err.to_string();
            assert!(msg.contains(&format!("operator `{op}`")) && msg.contains(field), "{msg}");

            let tmp = Tmp::new(&format!("ops-no-{field}-entry"));
            v["operators"].as_object_mut().unwrap().remove(op);
            install_std(&tmp.0, "^1.9", &v.to_string());
            let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
            assert!(err.to_string().contains(&format!("operator `{op}`")), "a table without `{op}` is refused: {err}");
        }
    }

    #[test]
    fn installed_std_operator_table_resolves() {
        let tmp = Tmp::new("ops-ok");
        install_std(&tmp.0, "^1.9", &table("-", r#"["rust"]"#));
        let data = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap();
        assert_eq!(data.std_version, "8.2.0");
        assert!(data.operators.contains("arithmetic"));
    }

    #[test]
    fn missing_std_is_not_installed_naming_std() {
        let tmp = Tmp::new("ops-missing");
        install_core(&tmp.0, "10.1.0", "1.9.0");
        let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
        assert_eq!(
            err,
            LanguageDataError::NotInstalled {
                package: STD_PACKAGE
            }
        );
        assert_eq!(err.code(), "ORB_BEHAVIOR_PACKAGE_NOT_INSTALLED");
        assert!(err.needs_install());
        let msg = err.to_string();
        assert!(msg.contains("@almadar/std is not installed"), "{msg}");
        assert!(msg.contains("run `orb update`"), "{msg}");
    }

    #[test]
    fn a_std_whose_language_range_the_installed_core_misses_is_incompatible_naming_both() {
        let tmp = Tmp::new("ops-range");
        install_std(&tmp.0, "^2", &table("-", r#"["rust"]"#));
        let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        let msg = err.to_string();
        assert!(
            msg.contains("@almadar/std@8.2.0") && msg.contains("^2") && msg.contains("1.9.0"),
            "{msg}"
        );
    }

    #[test]
    fn a_rust_target_operator_the_evaluator_lacks_is_refused() {
        let tmp = Tmp::new("ops-unimpl");
        install_std(
            &tmp.0,
            "^1.9",
            &table("zz/not-implemented", r#"["rust"]"#),
        );
        let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        assert!(!err.needs_install());
        assert!(err.to_string().contains("zz/not-implemented"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"]["language"] = json!("1.6.9");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        assert!(err.to_string().contains(LANGUAGE_READS), "{err}");
    }

    #[test]
    fn control_the_same_operator_outside_a_rust_category_is_accepted() {
        let tmp = Tmp::new("ops-ts-only");
        install_std(
            &tmp.0,
            "^1.9",
            &table("zz/not-implemented", r#"["ts"]"#),
        );
        assert!(load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").is_ok());
    }

    #[test]
    fn edge_malformed_table_and_missing_operators_field_are_invalid() {
        let tmp = Tmp::new("ops-invalid");
        let dir = install_std(&tmp.0, "^1.9", r#"{"operators":{}}"#);
        let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        assert!(err.to_string().contains("categories"), "{err}");

        fs::write(
            dir.join("package.json"),
            r#"{"name":"@almadar/std","version":"8.2.0","orbLanguage":{"language":"^1.9"}}"#,
        )
        .unwrap();
        let err = load_operator_data_for(&tmp.0, &tmp.0.join("store"), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("orbLanguage.operators"), "{err}");
    }

    fn bundle(language: &str, extra_op: &str) -> String {
        json!({
            "core": {
                "version": "10.1.0", "language": "1.9.0",
                "patterns": {"patterns": {"p": {}}}, "componentMapping": {"mappings": {}},
                "eventContracts": {"contracts": {}}, "services": {"services": {}},
                "bindingRules": {"guard": {"allowed": ["zz"]}},
                "programTypes": {"OrbitalValue": {"type": "object", "properties": {"behavior": {"type": "string", "required": true}}}},
                "protocols": orbital_core_base::json_value::from_json_str::<Value>(PROTOCOLS).unwrap(),
                "themes": [{"name": "zz", "tokens": {}}]
            },
            "std": {
                "version": "8.2.0", "language": language,
                "operators": orbital_core_base::json_value::from_json_str::<Value>(&table(extra_op, r#"["rust"]"#)).unwrap()
            },
            "vocabularies": [{
                "package": "lolo-zz", "version": "1.0.0", "language": language,
                "vocabulary": {"meta": {"code": "zz", "name": "Zz", "rtl": false},
                               "keywords": {"orbital": "zz-orbital"}}
            }]
        })
        .to_string()
    }

    #[test]
    fn a_language_bundle_carries_what_the_native_loaders_read() {
        let (lang, ops, packs) =
            parse_language_bundle(&bundle("^1.9", "-"), "17.12.0").unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].definition.keywords["orbital"], "zz-orbital");
        assert_eq!(lang.core_version, "10.1.0");
        assert!(lang.patterns.contains("\"p\""));
        assert!(lang.binding_rules.contains("\"zz\""));
        assert!(lang.program_types.contains("OrbitalValue"));
        assert_eq!(lang.protocols, PROTOCOLS);
        assert_eq!(lang.themes.len(), 1);
        assert_eq!(ops.std_version, "8.2.0");
        assert!(ops.operators.contains("arithmetic"));
    }

    #[test]
    fn a_language_bundle_gets_the_same_checks() {
        let err = parse_language_bundle(&bundle("^2", "-"), "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INCOMPATIBLE");
        let err = parse_language_bundle(&bundle("^1.9", "zz/not-implemented"), "17.12.0")
            .unwrap_err();
        assert!(err.to_string().contains("zz/not-implemented"), "{err}");
    }

    #[test]
    fn edge_a_bundle_missing_a_part_or_themes_is_invalid() {
        let err = parse_language_bundle(r#"{"core":{}}"#, "17.12.0").unwrap_err();
        assert_eq!(err.code(), "ORB_LANGUAGE_DATA_INVALID");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"]["themes"] = json!([]);
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("core.themes"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v.as_object_mut().unwrap().remove("vocabularies");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("vocabularies"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["vocabularies"][0]["language"] = json!("^2");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("lolo-zz"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"].as_object_mut().unwrap().remove("bindingRules");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("core.bindingRules"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"].as_object_mut().unwrap().remove("programTypes");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("core.programTypes"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"]["programTypes"] = json!({"OrbitalValue": {"type": "nonsense"}});
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("OrbitalValue"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"].as_object_mut().unwrap().remove("protocols");
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("core.protocols"), "{err}");
        let mut v: Value = orbital_core_base::json_value::from_json_str(&bundle("^1.9", "-")).unwrap();
        v["core"]["protocols"] = json!([]);
        let err = parse_language_bundle(&v.to_string(), "17.12.0").unwrap_err();
        assert!(err.to_string().contains("no rows"), "{err}");
    }
}
