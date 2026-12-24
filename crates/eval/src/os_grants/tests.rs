use super::*;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::os_grants::*;
use orbital_core_base::schema::OrbitalSchema;
use serde_json::json;

fn findings(schema: &OrbitalSchema, pass: OsGrantPass) -> Vec<OsGrantFinding> {
    os_grant_findings(schema, pass).expect("table")
}

mod static_check {
    use super::*;

    #[test]
    fn an_fs_read_grant_used_only_by_a_behavior_file_read_is_not_unused() {
        for behavior in [json!("./kit.lolo"), json!("@entity.path"), json!("kit"), json!("kit.lolo"), json!("@kits/kit.lolo")] {
            let grants = json!({ "anchored": { "fs": [{ "anchor": "cwd", "glob": "**", "modes": ["read"] }] } });
            let effects = json!([["behavior/describe", { "behavior": behavior }]]);
            assert!(!unused_final(grants, effects), "{behavior}");
        }
    }

    #[test]
    fn control_a_behavior_read_of_a_package_name_leaves_an_fs_grant_unused() {
        let grants = json!({ "anchored": { "fs": [{ "anchor": "cwd", "glob": "**", "modes": ["read"] }] } });
        assert!(unused_final(grants, json!([["behavior/describe", { "behavior": "almadar-std/std-button" }]])));
    }

    #[test]
    fn a_proc_grant_used_only_to_name_a_session_is_not_unused() {
        let grants = json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] });
        let found = final_of(grants, None, json!([["program/tick", { "guest": "g", "session": "s" }]]), json!({}));
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
    }

    #[test]
    fn control_a_proc_grant_with_no_proc_call_and_no_named_session_is_unused() {
        let grants = json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] });
        assert!(unused_final(grants, json!([["program/tick", { "guest": "g" }]])));
    }

    #[test]
    fn control_naming_a_session_without_the_grant_raises_no_missing() {
        let found = final_of(json!(null), None, json!([["program/tick", { "guest": "g", "session": "s" }]]), json!({}));
        assert!(!has(&found, OsGrantFindingCode::Missing), "{found:?}");
    }

    fn orbital(
        name: &str,
        grants: serde_json::Value,
        guard: Option<serde_json::Value>,
        effects: serde_json::Value,
        config: serde_json::Value,
    ) -> serde_json::Value {
        let mut transition =
            json!({ "from": "idle", "to": "idle", "event": "INIT", "effects": effects });
        if let Some(g) = guard {
            transition["guard"] = g;
        }
        let mut o = json!({
            "name": name,
            "entity": { "name": format!("{name}Row"), "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [{
                "name": format!("{name}Runner"), "linkedEntity": format!("{name}Row"), "config": config,
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT" }], "transitions": [transition] }
            }],
            "pages": []
        });
        if !grants.is_null() {
            o["osGrants"] = grants;
        }
        o
    }

    fn program(app: serde_json::Value, orbitals: Vec<serde_json::Value>) -> OrbitalSchema {
        let mut schema = json!({ "name": "fixture", "version": "1.0.0", "orbitals": orbitals });
        if !app.is_null() {
            schema["osGrants"] = app;
        }
        from_json_value(&schema).expect("schema")
    }

    fn one(grants: serde_json::Value, effects: serde_json::Value) -> Vec<OsGrantFinding> {
        findings(
            &program(
                json!(null),
                vec![orbital("Orders", grants, None, effects, json!({}))],
            ),
            OsGrantPass::Written,
        )
    }

    fn final_of(
        grants: serde_json::Value,
        guard: Option<serde_json::Value>,
        effects: serde_json::Value,
        config: serde_json::Value,
    ) -> Vec<OsGrantFinding> {
        findings(
            &program(json!(null), vec![orbital("Orders", grants, guard, effects, config)]),
            OsGrantPass::Final,
        )
    }

    fn unused_final(grants: serde_json::Value, effects: serde_json::Value) -> bool {
        has(&final_of(grants, None, effects, json!({})), OsGrantFindingCode::Unused)
    }

    fn has(found: &[OsGrantFinding], code: OsGrantFindingCode) -> bool {
        found.iter().any(|f| f.code == code)
    }

    #[cfg(feature = "wgsl")]
    fn shader(source: serde_json::Value) -> Vec<OsGrantFinding> {
        one(json!(null), json!([["gpu/shader-create", "@entity.device", source]]))
    }

    // EXEC-GPU-6: a literal WGSL source is checked statically.
    #[cfg(feature = "wgsl")]
    #[test]
    fn a_valid_literal_wgsl_has_no_shader_finding() {
        let found = shader(json!("// k\n@compute @workgroup_size(1) fn main() {}"));
        assert!(!has(&found, OsGrantFindingCode::ShaderInvalid), "{found:?}");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn an_invalid_literal_wgsl_is_shader_invalid_with_nagas_message() {
        let found = shader(json!("// k\n@compute @workgroup_size(1) fn main() { let x: u32 = 1.5; }"));
        let f = found.iter().find(|f| f.code == OsGrantFindingCode::ShaderInvalid).expect("shader-invalid");
        assert_eq!(f.call.as_deref(), Some("gpu/shader-create"));
        assert_eq!(f.argument, Some(2));
        assert!(f.entry.as_deref().is_some_and(|m| m.contains("error")), "{f:?}");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_config_fed_wgsl_is_checked_in_the_finished_program_once() {
        let effects = json!([["gpu/shader-create", "@entity.device", "@config.wgsl"]]);
        let knob = |source: &str| json!({ "wgsl": { "type": "string", "default": source } });
        let bad = final_of(json!(null), None, effects.clone(), knob("fn main( {"));
        assert_eq!(bad.iter().filter(|f| f.code == OsGrantFindingCode::ShaderInvalid).count(), 1, "{bad:?}");
        let good = final_of(json!(null), None, effects.clone(), knob("// k\n@compute @workgroup_size(1) fn main() {}"));
        assert!(!has(&good, OsGrantFindingCode::ShaderInvalid), "control: {good:?}");
        let written = one(json!(null), effects);
        assert!(!has(&written, OsGrantFindingCode::ShaderInvalid), "the written pass leaves a knob to the finished one");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_wgsl_source_opening_with_an_attribute_is_a_binding_and_is_not_checked() {
        let found = shader(json!("@compute @workgroup_size(1) fn main( {"));
        assert!(!has(&found, OsGrantFindingCode::ShaderInvalid), "G-ORB-392: a leading @ reads as a binding: {found:?}");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_computed_wgsl_source_is_not_checked() {
        let found = shader(json!("@entity.source"));
        assert!(!has(&found, OsGrantFindingCode::ShaderInvalid), "{found:?}");
    }

    #[cfg(feature = "wgsl")]
    const BOUND_WGSL: &str = "// k\n@group(0) @binding(0) var<storage, read> a: array<f32>;\n@group(0) @binding(1) var<storage, read_write> out: array<f32>;\n@group(0) @binding(2) var t: texture_2d<f32>;\n@compute @workgroup_size(1) fn main() { out[0] = a[0]; }\n@compute @workgroup_size(1) fn other() { let d = textureDimensions(t); out[0] = f32(d.x); }";

    #[cfg(feature = "wgsl")]
    fn emit_to(success: &str) -> serde_json::Value {
        json!({ "emit": { "success": success, "failure": "FAILED" } })
    }

    /// A trait that builds a shader, a pipeline (entry `entry`) and then a bind group of `entries` on `pipeline`.
    #[cfg(feature = "wgsl")]
    fn bound(entry: serde_json::Value, pipeline: &str, entries: serde_json::Value, config: serde_json::Value, extra: serde_json::Value) -> Vec<OsGrantFinding> {
        let mut transitions = vec![
            json!({ "from": "idle", "to": "idle", "event": "SHADE", "effects": [["gpu/shader-create", "@entity.device", BOUND_WGSL, emit_to("SHADER")]] }),
            json!({ "from": "idle", "to": "idle", "event": "SHADER", "effects": [["gpu/pipeline-create", "@entity.device", { "kind": "compute", "shader": "@payload.shader", "entry": entry }, emit_to("PIPE")]] }),
            json!({ "from": "idle", "to": "idle", "event": "PIPE", "effects": [["set", "@entity.pipeline", "@payload.pipeline"], ["gpu/bind-group-create", pipeline, 0, entries.clone(), emit_to("BOUND")]] }),
            json!({ "from": "idle", "to": "idle", "event": "BIND", "effects": [["gpu/bind-group-create", "@entity.pipeline", 0, entries, emit_to("BOUND")]] }),
            json!({ "from": "idle", "to": "idle", "event": "DROP", "effects": [["set", "@entity.pipeline", null]] }),
        ];
        if let serde_json::Value::Array(more) = extra {
            transitions.extend(more);
        }
        let schema = json!({ "name": "fixture", "version": "1.0.0", "orbitals": [{
            "name": "Gpu",
            "entity": { "name": "GpuRow", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [{ "name": "GpuRunner", "linkedEntity": "GpuRow", "config": config,
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions } }],
            "pages": []
        }] });
        let schema: OrbitalSchema = from_json_value(&schema).expect("schema");
        let written = findings(&schema, OsGrantPass::Written);
        assert!(!has(&written, OsGrantFindingCode::BindingMismatch), "the finished pass alone checks bindings: {written:?}");
        findings(&schema, OsGrantPass::Final).into_iter().filter(|f| f.code == OsGrantFindingCode::BindingMismatch).collect()
    }

    #[cfg(feature = "wgsl")]
    fn buffers(bindings: &[u32]) -> serde_json::Value {
        json!(bindings.iter().map(|b| json!({ "binding": b, "buffer": "@entity.buf" })).collect::<Vec<_>>())
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_bind_group_that_fits_its_traced_pipeline_has_no_finding() {
        let found = bound(json!("main"), "@payload.pipeline", buffers(&[0, 1]), json!({}), json!(null));
        assert!(found.is_empty(), "{found:?}");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_binding_the_entry_point_uses_but_the_entries_leave_out_is_a_mismatch_at_both_sites() {
        let found = bound(json!("main"), "@payload.pipeline", buffers(&[0]), json!({}), json!(null));
        assert_eq!(found.len(), 2, "the @payload site and the @entity site: {found:?}");
        for f in &found {
            assert_eq!(f.call.as_deref(), Some("gpu/bind-group-create"));
            assert_eq!(f.argument, Some(3));
            assert!(f.entry.as_deref().is_some_and(|m| m.contains("uses binding 1 (buffer)")), "{f:?}");
        }
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_binding_the_entry_point_does_not_use_is_a_mismatch() {
        let mut entries = buffers(&[0, 1]);
        entries.as_array_mut().unwrap().push(json!({ "binding": 2, "texture": "@entity.tex" }));
        let found = bound(json!("main"), "@entity.pipeline", entries, json!({}), json!(null));
        assert!(found.iter().any(|f| f.entry.as_deref().is_some_and(|m| m.contains("binding 2 is not used by group 0 of entry point main"))), "{found:?}");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_config_chosen_entry_point_is_checked_with_the_resource_kind() {
        let knob = json!({ "entry": { "type": "string", "default": "other" } });
        let found = bound(json!("@config.entry"), "@entity.pipeline", buffers(&[1, 2]), knob.clone(), json!(null));
        assert!(found.iter().any(|f| f.entry.as_deref().is_some_and(|m| m.contains("binding 2 of group 0 is a texture in the WGSL, given a buffer"))), "{found:?}");
        let mut fits = buffers(&[1]);
        fits.as_array_mut().unwrap().push(json!({ "binding": 2, "texture": "@entity.tex" }));
        let control = bound(json!("@config.entry"), "@entity.pipeline", fits, knob, json!(null));
        assert!(control.is_empty(), "control: {control:?}");
    }

    #[cfg(feature = "wgsl")]
    #[test]
    fn a_pipeline_the_trace_cannot_follow_is_left_to_the_run_time_check() {
        let listened = bound(json!("main"), "@payload.pipeline", buffers(&[0]), json!({}), json!([
            { "from": "idle", "to": "idle", "event": "OUTSIDE", "effects": [["emit", "PIPE", { "pipeline": "@payload.p" }]] }
        ]));
        assert!(listened.iter().all(|f| !f.site.contains("transitions[2]")), "PIPE can also arrive by an emit: {listened:?}");
        let computed = bound(json!("main"), "@payload.pipeline", buffers(&[0]), json!({}), json!([
            { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["set", "@entity.pipeline", ["object/get", "@payload", "p"]]] }
        ]));
        assert!(computed.iter().all(|f| !f.site.contains("transitions[3]")), "a computed set makes @entity.pipeline untraceable: {computed:?}");
    }

    fn read_data() -> serde_json::Value {
        json!({ "fs": [{ "glob": "/data/**", "modes": ["read"] }] })
    }

    // A write that may create its target (`write_target` asks for `create` when the target is missing) uses `create`.
    #[test]
    fn an_env_grant_used_only_as_an_exec_anchor_is_not_unused() {
        let grants = json!({ "env": ["ORB_CHROME"] });
        let effects = json!([["os/spawn", "chrome", [], { "commands": [{ "anchor": { "env": "ORB_CHROME" } }] }]]);
        assert!(!unused_final(grants, effects));
    }

    #[test]
    fn a_pure_read_with_a_table_grant_uses_its_introspect_grant() {
        let sched = json!({ "sched": [{ "target": "introspect", "kinds": ["read"] }] });
        let proc_ = json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] });
        assert!(!unused_final(sched.clone(), json!([["set", "@entity.q", ["sched/queues"]]])));
        assert!(!unused_final(sched, json!([["set", "@entity.q", ["sched/units", { "guest": "@entity.g" }]]])));
        assert!(!unused_final(proc_, json!([["set", "@entity.t", ["proc/table"]]])));
    }

    #[test]
    fn control_an_introspect_grant_with_no_read_is_unused_and_a_read_of_another_family_does_not_use_it() {
        let sched = json!({ "sched": [{ "target": "introspect", "kinds": ["read"] }] });
        assert!(unused_final(sched.clone(), json!([["set", "@entity.q", 1]])));
        assert!(unused_final(sched, json!([["set", "@entity.t", ["proc/table"]]])));
    }

    #[test]
    fn control_an_env_grant_used_nowhere_is_unused() {
        let grants = json!({ "env": ["ORB_CHROME"] });
        assert!(unused_final(grants, json!([["os/spawn", "chrome", [], {}]])));
    }

    #[test]
    fn a_write_that_may_create_its_target_uses_the_create_mode() {
        let wc = json!({ "fs": [{ "glob": "/data/**", "modes": ["write", "create"] }] });
        for effects in [
            json!([["os/write-file", "/data/a", "x"]]),
            json!([["os/append-file", "/data/a", "x"]]),
            json!([["os/copy", "/data/a", "/data/b"]]),
        ] {
            let grants = json!({ "fs": [{ "glob": "/data/**", "modes": ["read", "write", "create"] }] });
            let found = final_of(grants, None, effects.clone(), json!({}));
            let labels: Vec<&str> = found.iter().filter_map(|f| f.entry.as_deref()).collect();
            assert!(labels.iter().all(|l| !l.contains("create")), "create is used: {labels:?}");
        }
        let found = final_of(wc.clone(), None, json!([["os/write-file", "/data/a", "x"]]), json!({}));
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
        let found = final_of(wc, None, json!([["os/write-file", ["str/concat", "/data/", "@payload.name"], "x"]]), json!({}));
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
    }

    #[test]
    fn control_create_stays_unused_for_a_call_that_never_creates_and_read_stays_unused_beside_a_write() {
        let wc = json!({ "fs": [{ "glob": "/data/**", "modes": ["write", "create"] }] });
        let found = final_of(wc.clone(), None, json!([["os/read-file", "/data/a"]]), json!({}));
        assert!(
            found.iter().any(|f| f.code == OsGrantFindingCode::Unused && f.entry.as_deref().is_some_and(|e| e.contains("create"))),
            "{found:?}"
        );
        let rwc = json!({ "fs": [{ "glob": "/data/**", "modes": ["read", "write", "create"] }] });
        let found = final_of(rwc, None, json!([["os/write-file", "/data/a", "x"]]), json!({}));
        let unused: Vec<&str> = found
            .iter()
            .filter(|f| f.code == OsGrantFindingCode::Unused)
            .filter_map(|f| f.entry.as_deref())
            .collect();
        assert!(unused.len() == 1 && unused[0].contains("read"), "{unused:?}");
    }

    #[test]
    fn a_write_under_a_write_only_grant_misses_nothing_and_a_create_less_grant_is_not_asked_for_create() {
        let found = final_of(
            json!({ "fs": [{ "glob": "/data/**", "modes": ["write"] }] }),
            None,
            json!([["os/write-file", "/data/a", "x"], ["os/append-file", "/data/a", "x"]]),
            json!({}),
        );
        assert!(!has(&found, OsGrantFindingCode::Missing), "{found:?}");
        let copied = final_of(
            json!({ "fs": [{ "glob": "/data/**", "modes": ["read", "write"] }] }),
            None,
            json!([["os/copy", "/data/a", "/data/b"]]),
            json!({}),
        );
        assert!(!has(&copied, OsGrantFindingCode::Missing), "{copied:?}");
    }

    fn suffix_write(pieces: serde_json::Value, glob: &str) -> Vec<OsGrantFinding> {
        one(
            json!({ "fs": [{ "glob": glob, "modes": ["write"] }] }),
            json!([["os/write-file", pieces, "x"]]),
        )
    }

    fn cost_path() -> serde_json::Value {
        json!(["str/concat", "/", ["str/slice", "@entity.file", 1, ["str/len", "@entity.file"]], ".cost.json"])
    }

    #[test]
    fn an_unanchored_concat_with_a_literal_suffix_is_covered_by_a_grant_scoped_to_that_suffix() {
        let found = suffix_write(cost_path(), "/**/*.cost.json");
        assert!(!has(&found, OsGrantFindingCode::Missing), "{found:?}");
        let wide = suffix_write(cost_path(), "/**");
        assert!(!has(&wide, OsGrantFindingCode::Missing), "control: the whole tree still covers it: {wide:?}");
    }

    #[test]
    fn an_unanchored_concat_with_a_literal_suffix_is_missing_under_a_grant_for_another_tree() {
        let found = suffix_write(cost_path(), "/tmp/**");
        assert!(has(&found, OsGrantFindingCode::Missing), "{found:?}");
        let other = suffix_write(cost_path(), "/**/*.txt");
        assert!(has(&other, OsGrantFindingCode::Missing), "{other:?}");
    }

    #[test]
    fn an_unanchored_concat_without_a_literal_suffix_still_needs_the_whole_tree() {
        let path = json!(["str/concat", "/", "@entity.file"]);
        let found = suffix_write(path.clone(), "/**/*.cost.json");
        assert!(has(&found, OsGrantFindingCode::Missing), "{found:?}");
        let wide = suffix_write(path, "/**");
        assert!(!has(&wide, OsGrantFindingCode::Missing), "{wide:?}");
    }

    #[test]
    fn an_unanchored_concat_whose_suffix_holds_a_slash_still_needs_the_whole_tree() {
        let path = json!(["str/concat", "/", "@entity.file", "/x.cost.json"]);
        let found = suffix_write(path, "/**/*.cost.json");
        assert!(has(&found, OsGrantFindingCode::Missing), "{found:?}");
    }

    // G-CROSS-265: the entry a missing grant suggests is one the entry check accepts: an absolute glob, never a relative path.
    #[test]
    fn a_relative_path_suggests_an_absolute_glob_not_a_relative_entry() {
        let relative = one(json!(null), json!([["os/read-file", "."]]));
        let f = relative.iter().find(|f| f.code == OsGrantFindingCode::Missing).expect("a missing finding");
        let grant = f.grant.as_deref().unwrap();
        assert!(grant.contains("absolute glob") && !grant.starts_with("fs: { \".\""), "{grant}");
        let absolute = one(json!(null), json!([["os/read-file", "/etc/passwd"]]));
        let control = absolute.iter().find(|f| f.code == OsGrantFindingCode::Missing).expect("a missing finding");
        assert_eq!(control.grant.as_deref(), Some("fs: { \"/etc/passwd\": [read] }"), "control");
    }

    // EXEC-GRANTS-1: the kernel static grant check behind program/os-grants.
    #[test]
    fn a_call_outside_the_grants_is_missing_and_inside_is_not() {
        let outside = one(read_data(), json!([["os/read-file", "/etc/passwd"]]));
        assert!(has(&outside, OsGrantFindingCode::Missing));
        let f = outside
            .iter()
            .find(|f| f.code == OsGrantFindingCode::Missing)
            .unwrap();
        assert_eq!(
            (f.orbital.as_deref(), f.call.as_deref(), f.app),
            (Some("Orders"), Some("os/read-file"), Some(true))
        );
        assert_eq!(f.grant.as_deref(), Some("fs: { \"/etc/passwd\": [read] }"));
        assert!(has(
            &one(read_data(), json!([["os/write-file", "/data/a", "x"]])),
            OsGrantFindingCode::Missing
        ));
        assert!(has(
            &one(json!(null), json!([["os/memory-info"]])),
            OsGrantFindingCode::Missing
        ));
        assert!(
            one(read_data(), json!([["os/read-file", "/data/a"]])).is_empty(),
            "control"
        );
    }

    #[test]
    fn a_statically_false_guard_needs_no_grant_and_its_grant_is_unused() {
        let run = |guard: serde_json::Value, effects: serde_json::Value| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Orders",
                        read_data(),
                        Some(guard),
                        effects,
                        json!({}),
                    )],
                ),
                OsGrantPass::Written,
            )
        };
        let passwd = json!([["os/read-file", "/etc/passwd"]]);
        assert!(!has(
            &run(json!(["!=", "", ""]), passwd.clone()),
            OsGrantFindingCode::Missing
        ));
        assert!(
            has(
                &run(json!(["=", "", ""]), passwd.clone()),
                OsGrantFindingCode::Missing
            ),
            "control: true guard"
        );
        assert!(
            has(
                &run(json!(["=", "@entity.id", ""]), passwd),
                OsGrantFindingCode::Missing
            ),
            "control: undecided guard"
        );
        assert!(
            !has(
                &run(json!(["!=", "", ""]), json!([["os/read-file", "/data/a"]])),
                OsGrantFindingCode::Unused
            ),
            "the written pass never reports unused"
        );
        assert!(has(
            &final_of(read_data(), Some(json!(["!=", "", ""])), json!([["os/read-file", "/data/a"]]), json!({})),
            OsGrantFindingCode::Unused
        ));
    }

    // G-ORBITAL-CORE-101: a knob-gated read is dead only until the composing app sets the knob.
    fn net_pattern(target: &str) -> serde_json::Value {
        json!({ "net": [{ "target": target, "kinds": ["tcp"] }] })
    }

    // An empty host knob is the remote-box-off value: it names no address, so no grant can cover it and none is asked.
    #[test]
    fn an_empty_config_host_asks_no_net_grant() {
        let run = |host: &str| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Fleet",
                        json!(null),
                        None,
                        json!([["os/tcp-connect", "@config.host", "@config.port"]]),
                        json!({ "host": { "type": "string", "default": host }, "port": { "type": "number", "default": 443 } }),
                    )],
                ),
                OsGrantPass::Final,
            )
        };
        assert!(run("").is_empty(), "{:?}", run(""));
        assert!(has(&run("central.example.test"), OsGrantFindingCode::Missing), "control: a set host still asks its grant");
    }

    #[test]
    fn a_missing_finding_says_whether_its_target_is_literal_or_chosen_per_call() {
        let per_call = one(json!(null), json!([["os/tcp-connect", "@payload.host", 443]]));
        let f = per_call.iter().find(|f| f.code == OsGrantFindingCode::Missing).unwrap();
        assert_eq!(f.bounded, Some(false));
        let literal = one(json!(null), json!([["os/tcp-connect", "api.example.test", 80, {}]]));
        let f = literal.iter().find(|f| f.code == OsGrantFindingCode::Missing).unwrap();
        assert_eq!(f.bounded, Some(true));
        let fed = final_of(
            json!(null),
            None,
            json!([["os/tcp-connect", knob_let(json!("127.0.0.1")), knob_let(json!(8080)), {}]]),
            json!({}),
        );
        let f = fed.iter().find(|f| f.code == OsGrantFindingCode::Missing).unwrap();
        assert_eq!((f.via, f.bounded), (Some(OsGrantVia::Config), Some(true)));
        let fed_pattern = final_of(
            json!(null),
            None,
            json!([["os/tcp-connect", "@payload.host", knob_let(json!(443)), {}]]),
            json!({}),
        );
        let f = fed_pattern.iter().find(|f| f.code == OsGrantFindingCode::Missing).unwrap();
        assert_eq!(f.bounded, Some(false));
        let json = serde_json::to_value(&per_call[0]).unwrap();
        assert_eq!(json["bounded"], false);
    }

    // G-ORBITAL-CORE-096: a host chosen per call is covered by a declared host-pattern grant at its port.
    #[test]
    fn a_dynamic_host_is_covered_only_by_a_host_pattern_grant_at_its_port() {
        let connect = json!([["os/tcp-connect", "@payload.host", 443]]);
        let pattern = net_pattern("*.notify.windows.com:443");
        assert!(one(pattern.clone(), connect.clone()).is_empty(), "covered");
        assert!(!unused_final(pattern.clone(), connect.clone()), "the pattern entry is used");
        let wrong_port = one(net_pattern("*.notify.windows.com:80"), connect.clone());
        assert!(has(&wrong_port, OsGrantFindingCode::Missing), "control: other port");
        let exact = one(net_pattern("db.internal:443"), connect.clone());
        assert!(has(&exact, OsGrantFindingCode::Missing), "control: an exact grant does not cover a chosen host");
        assert!(has(&one(json!(null), connect.clone()), OsGrantFindingCode::Missing), "control: no grant");
        let missing = one(json!(null), connect.clone());
        let f = missing.iter().find(|f| f.code == OsGrantFindingCode::Missing).unwrap();
        assert_eq!(f.grant.as_deref(), Some("net: { \"*.<domain>:443\": [tcp] }"));
        assert!(
            unused_final(pattern.clone(), json!([["os/tcp-connect", "db.internal", 443]])),
            "control: a literal host does not use the pattern"
        );
        let exact_ok = one(net_pattern("db.internal:443"), json!([["os/tcp-connect", "db.internal", 443]]));
        assert!(exact_ok.is_empty(), "control: exact grants unchanged");
        let dynamic_port = one(pattern, json!([["os/tcp-connect", "@payload.host", "@payload.port"]]));
        assert!(has(&dynamic_port, OsGrantFindingCode::TargetNotStatic), "control: a dynamic port stays not static");
    }

    #[test]
    fn a_per_call_host_at_a_port_uses_every_net_entry_at_that_port_and_transport() {
        let connect = json!([["os/tcp-connect", "@payload.host", 443]]);
        assert!(!unused_final(net_pattern("upload.wikimedia.org:443"), connect.clone()), "the literal entry is reachable by the per-call host");
        assert!(unused_final(net_pattern("upload.wikimedia.org:80"), connect.clone()), "control: another port stays unused");
        let udp = json!({ "net": [{ "target": "upload.wikimedia.org:443", "kinds": ["udp"] }] });
        assert!(unused_final(udp, connect), "control: another transport stays unused");
        assert!(
            unused_final(net_pattern("upload.wikimedia.org:443"), json!([["os/tcp-connect", "db.internal", 443]])),
            "control: a literal-host call uses only its own entry"
        );
    }

    // G-ORBITAL-CORE-096: a connect whose literal host is itself a pattern (a dynamic-host client's config host) is covered by that same pattern grant.
    #[test]
    fn a_literal_pattern_host_is_covered_by_the_same_pattern_grant_only() {
        let connect = json!([["os/tcp-connect", "*.notify.windows.com", 443]]);
        let same = net_pattern("*.notify.windows.com:443");
        assert!(one(same.clone(), connect.clone()).is_empty(), "covered");
        assert!(!unused_final(same.clone(), connect.clone()), "the pattern entry is used");
        let other_domain = one(net_pattern("*.example.com:443"), connect.clone());
        assert!(has(&other_domain, OsGrantFindingCode::Missing), "control: another domain's pattern");
        let wider = one(net_pattern("*.windows.com:443"), connect.clone());
        assert!(has(&wider, OsGrantFindingCode::Missing), "control: a different pattern is not the same entry");
        let wrong_port = one(net_pattern("*.notify.windows.com:80"), connect.clone());
        assert!(has(&wrong_port, OsGrantFindingCode::Missing), "control: other port");
        let exact = one(net_pattern("db.internal:443"), connect.clone());
        assert!(has(&exact, OsGrantFindingCode::Missing), "control: an exact grant");
        assert!(has(&one(json!(null), connect), OsGrantFindingCode::Missing), "control: no grant");
        let concrete = json!([["os/tcp-connect", "db5.notify.windows.com", 443]]);
        assert!(one(same, concrete.clone()).is_empty(), "control: a concrete host under the pattern");
        assert!(has(&one(net_pattern("*.example.com:443"), concrete), OsGrantFindingCode::Missing), "control: concrete host, other domain");
    }

    #[test]
    fn a_malformed_host_pattern_grant_is_an_invalid_entry() {
        for target in [
            "*.com:443",
            "*:443",
            "a.*.example.com:443",
            "*.*.example.com:443",
            "*x.example.com:443",
            "www.*.com:443",
            "*.example.*:443",
            "*..example.com:443",
            "*.1.2:443",
            "*.example.com",
            "*.example.com:99999",
        ] {
            assert!(has(&one(net_pattern(target), json!([])), OsGrantFindingCode::EntryInvalid), "{target}");
        }
        for target in ["*.notify.windows.com:443", "*.example.co.uk:8443", "*.a-b.example.com:443"] {
            assert!(!has(&one(net_pattern(target), json!([])), OsGrantFindingCode::EntryInvalid), "control {target}");
        }
    }

    #[test]
    fn a_grant_behind_a_knob_gated_call_is_unused_only_in_the_final_pass_and_only_when_the_knob_leaves_it_dead() {
        let read = json!([["os/read-file", "/data/a"]]);
        let defaults = json!(["and", ["!=", "@config.pack", ""], ["=", "@config.transport", "file"]]);
        let knobs = json!({
            "pack": { "type": "string", "default": "" },
            "transport": { "type": "string", "default": "http" }
        });
        let written = findings(
            &program(
                json!(null),
                vec![orbital("Orders", read_data(), Some(defaults), read.clone(), knobs.clone())],
            ),
            OsGrantPass::Written,
        );
        assert!(written.is_empty(), "atom alone, guard live at the defaults' read: {written:?}");
        let enabled = json!(["and", ["!=", "pack", ""], ["=", "file", "file"]]);
        let used = final_of(read_data(), Some(enabled), read.clone(), json!({}));
        assert!(used.is_empty(), "composed with the knobs on: {used:?}");
        let dead = json!(["and", ["!=", "", ""], ["=", "file", "file"]]);
        let idle = final_of(read_data(), Some(dead), read.clone(), json!({}));
        assert!(has(&idle, OsGrantFindingCode::Unused), "composed with the knobs off: {idle:?}");
        let missing = findings(
            &program(
                json!(null),
                vec![orbital("Orders", read_data(), Some(json!(["=", "@config.transport", "file"])), json!([["os/read-file", "/etc/passwd"]]), knobs)],
            ),
            OsGrantPass::Written,
        );
        assert!(has(&missing, OsGrantFindingCode::Missing), "control: missing is still reported in the written pass");
        let app_idle = findings(
            &program(read_data(), vec![orbital("Orders", json!(null), None, json!([]), json!({}))]),
            OsGrantPass::Final,
        );
        assert!(has(&app_idle, OsGrantFindingCode::Unused), "control: an app entry nothing uses");
    }

    /// EXEC-GRANTS-2: grants are never pooled across orbitals.
    #[test]
    fn grants_are_per_orbital_and_the_app_level_reaches_every_orbital() {
        let read = json!([["os/read-file", "/data/a"]]);
        let split = findings(
            &program(
                json!(null),
                vec![
                    orbital("Orders", read_data(), None, read.clone(), json!({})),
                    orbital("Billing", json!(null), None, read.clone(), json!({})),
                ],
            ),
            OsGrantPass::Written,
        );
        let missing: Vec<_> = split
            .iter()
            .filter(|f| f.code == OsGrantFindingCode::Missing)
            .collect();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].orbital.as_deref(), Some("Billing"));
        let app = findings(
            &program(
                read_data(),
                vec![
                    orbital("Orders", json!(null), None, read.clone(), json!({})),
                    orbital("Billing", json!(null), None, read, json!({})),
                ],
            ),
            OsGrantPass::Written,
        );
        assert!(app.is_empty(), "{app:?}");
    }

    #[test]
    fn a_computed_target_is_not_static_and_a_literal_or_handle_is_fine() {
        for effect in [
            json!(["os/read-file", "@payload.path"]),
            json!(["os/read-file", ["str/concat", "@payload.name", "/x"]]),
            json!(["os/spawn", "@payload.cmd", []]),
            json!(["os/tcp-connect", "db.internal", "@payload.port"]),
            json!(["os/getenv", "@payload.name"]),
        ] {
            let found = one(read_data(), json!([effect.clone()]));
            assert!(has(&found, OsGrantFindingCode::TargetNotStatic), "{effect}");
        }
        let found = one(read_data(), json!([["os/read-file", "@payload.path"]]));
        assert_eq!(
            found
                .iter()
                .find(|f| f.code == OsGrantFindingCode::TargetNotStatic)
                .unwrap()
                .argument,
            Some(1)
        );
        let handle = one(json!(null), json!([["os/close", "@payload.fd"]]));
        assert!(handle.is_empty(), "{handle:?}");
        assert!(!has(
            &one(read_data(), json!([["os/read-file", "/data/a"]])),
            OsGrantFindingCode::TargetNotStatic
        ));
    }

    #[test]
    fn a_config_rooted_target_is_deferred_and_a_directory_prefix_is_covered() {
        let config = one(json!(null), json!([["os/spawn", "@config.cmd", []]]));
        assert!(config.is_empty(), "{config:?}");
        for target in [
            json!("@payload.cmd"),
            json!("@entity.cmd"),
            json!(["object/get", "@payload.job", "command"]),
        ] {
            assert!(has(
                &one(json!(null), json!([["os/spawn", target, []]])),
                OsGrantFindingCode::TargetNotStatic
            ));
        }
        let covered = one(
            read_data(),
            json!([["os/read-file", ["str/concat", "/data/", "@payload.name"]]]),
        );
        assert!(covered.is_empty(), "{covered:?}");
        let uncovered = one(
            read_data(),
            json!([["os/read-file", ["str/concat", "/etc/", "@payload.name"]]]),
        );
        assert!(has(&uncovered, OsGrantFindingCode::Missing));
        let wrong_mode = one(
            read_data(),
            json!([[
                "os/write-file",
                ["str/concat", "/data/", "@payload.name"],
                "x"
            ]]),
        );
        assert!(has(&wrong_mode, OsGrantFindingCode::Missing));
        for target in [
            json!(["str/concat", "@payload.name", "/x"]),
            json!(["str/concat", "/data", "@payload.name"]),
            json!(["str/upper", "/data/"]),
        ] {
            assert!(has(
                &one(read_data(), json!([["os/read-file", target]])),
                OsGrantFindingCode::TargetNotStatic
            ));
        }
    }

    #[test]
    fn an_entry_no_call_uses_is_unused_and_an_entry_that_matches_nothing_is_invalid() {
        let grants =
            json!({ "fs": [{ "glob": "/data/**", "modes": ["read", "write"] }], "exec": ["git"] });
        let found = final_of(grants, None, json!([["os/read-file", "/data/a"]]), json!({}));
        let labels: Vec<&str> = found
            .iter()
            .filter(|f| f.code == OsGrantFindingCode::Unused)
            .filter_map(|f| f.entry.as_deref())
            .collect();
        assert_eq!(labels.len(), 2, "{labels:?}");
        assert!(
            labels.iter().any(|m| m.contains("write")) && labels.iter().any(|m| m.contains("exec"))
        );
        assert!(
            !unused_final(read_data(), json!([["os/read-file", "/data/a"]])),
            "control"
        );
        for grants in [
            json!({ "fs": [{ "glob": "data/**", "modes": ["read"] }] }),
            json!({ "fs": [{ "glob": "/a/../b", "modes": ["read"] }] }),
            json!({ "fs": [{ "glob": "/a/**", "modes": [] }] }),
            json!({ "exec": ["git status"] }),
            json!({ "net": [{ "target": "db.internal", "kinds": ["tcp"] }] }),
            json!({ "env": ["A=B"] }),
        ] {
            assert!(
                has(
                    &one(grants.clone(), json!([])),
                    OsGrantFindingCode::EntryInvalid
                ),
                "{grants}"
            );
        }
        let good = json!({ "fs": [{ "glob": "/a/**", "modes": ["read"] }], "exec": ["git"], "net": [{ "target": "db.internal:5432", "kinds": ["tcp"] }], "env": ["HOME"] });
        assert!(
            !has(&one(good, json!([])), OsGrantFindingCode::EntryInvalid),
            "control"
        );
        let app = findings(
            &program(
                json!({ "exec": [""] }),
                vec![orbital("Orders", json!(null), None, json!([]), json!({}))],
            ),
            OsGrantPass::Written,
        );
        assert!(has(&app, OsGrantFindingCode::EntryInvalid));
    }

    #[test]
    fn an_app_entry_is_used_when_any_orbital_uses_it() {
        let read = json!([["os/read-file", "/data/a"]]);
        let used = findings(
            &program(
                read_data(),
                vec![
                    orbital("Orders", json!(null), None, read, json!({})),
                    orbital("Billing", json!(null), None, json!([]), json!({})),
                ],
            ),
            OsGrantPass::Final,
        );
        assert!(used.is_empty(), "{used:?}");
        let idle = findings(
            &program(
                read_data(),
                vec![orbital("Orders", json!(null), None, json!([]), json!({}))],
            ),
            OsGrantPass::Final,
        );
        let f = idle
            .iter()
            .find(|f| f.code == OsGrantFindingCode::Unused)
            .expect("unused");
        assert_eq!(f.orbital, None);
    }

    fn signed(name: serde_json::Value) -> serde_json::Value {
        json!([["let", [["sig", ["hmac/sha", 256, "credential", name, "@payload.m", "hex"]]], ["emit", "OK", { "sig": "@sig" }]]])
    }

    #[test]
    fn a_credential_a_knob_names_uses_its_env_grant() {
        let knob = json!({ "key": { "type": "secret", "default": "STORAGE_SECRET" } });
        let found = final_of(json!({ "env": ["STORAGE_SECRET"] }), None, signed(json!("@config.key")), knob.clone());
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
        let other = final_of(json!({ "env": ["OTHER_SECRET"] }), None, signed(json!("@config.key")), knob);
        assert!(has(&other, OsGrantFindingCode::Unused), "control: a grant the knob does not name stays unused");
    }

    #[test]
    fn an_env_name_a_guest_is_opened_with_from_a_knob_uses_its_grant() {
        let open = json!([["program/open", "@entity.source", { "grants": { "env": "@config.guestEnv" } }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]]);
        let knob = json!({ "guestEnv": { "type": "array", "default": ["PERSONA_OWNS"] } });
        let found = final_of(json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "env": ["PERSONA_OWNS"] }), None, open.clone(), knob.clone());
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
        let other = final_of(json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "env": ["OTHER"] }), None, open, knob);
        assert!(has(&other, OsGrantFindingCode::Unused), "control: a name the guest is not opened with stays unused");
        let literal = json!([["program/open", "@entity.source", { "grants": { "env": ["list", "PERSONA_OWNS"] } }, { "emit": { "success": "OPENED", "failure": "FAILED" } }]]);
        assert!(!unused_final(json!({ "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "env": ["PERSONA_OWNS"] }), literal));
    }

    #[test]
    fn a_literal_hmac_credential_uses_its_env_grant() {
        assert!(!unused_final(json!({ "env": ["STORAGE_SECRET"] }), signed(json!("STORAGE_SECRET"))));
        let text_key = json!([["let", [["sig", ["hmac/sha", 256, "text", "STORAGE_SECRET", "@payload.m", "hex"]]], ["emit", "OK", { "sig": "@sig" }]]]);
        assert!(unused_final(json!({ "env": ["STORAGE_SECRET"] }), text_key), "control: a text key names no credential");
    }

    #[test]
    fn an_inherited_spawn_env_entry_uses_and_needs_its_env_grant() {
        let spawn = json!([["os/spawn", "git", [], { "env": { "PATH": null } }]]);
        assert!(one(json!({ "exec": ["git"], "env": ["PATH"] }), spawn.clone()).is_empty());
        assert!(has(
            &one(json!({ "exec": ["git"] }), spawn),
            OsGrantFindingCode::Missing
        ));
        let literal = final_of(
            json!({ "exec": ["git"], "env": ["HOME"] }),
            None,
            json!([["os/spawn", "git", [], { "env": { "HOME": "/bin" } }]]),
            json!({}),
        );
        assert!(
            has(&literal, OsGrantFindingCode::Unused),
            "control: a literal value uses no env grant"
        );
        let path = one(json!({ "exec": ["git"] }), json!([["os/spawn", "git", [], { "env": { "PATH": "/bin" } }]]));
        assert!(has(&path, OsGrantFindingCode::Missing), "a literal PATH needs its env grant");
        assert!(one(json!({ "exec": ["git"], "env": ["PATH"] }), json!([["os/spawn", "git", [], { "env": { "PATH": "/bin" } }]])).is_empty());
    }

    #[test]
    fn a_read_whose_path_is_fed_by_config_may_use_any_read_grant_its_prefix_reaches() {
        let config = json!({ "appsDir": { "type": "string", "default": "/srv/orb/apps" } });
        let read = json!([["os/read-file", ["str/concat", "@config.appsDir", "/", "@entity.id", "/app.env"], {"emit": {"success": "INIT"}}]]);
        let unused = |grants: serde_json::Value| has(&final_of(grants, None, read.clone(), config.clone()), OsGrantFindingCode::Unused);
        for glob in ["/**/app.env", "/**/*.orb", "/srv/**/app.env", "/srv/orb/apps/**/*.env"] {
            assert!(!unused(json!({ "fs": [{ "glob": glob, "modes": ["read"] }] })), "{glob} is reachable");
        }
        assert!(!unused(json!({ "anchored": { "fs": [{ "anchor": "cwd", "glob": "**/*.lolo", "modes": ["read"] }] } })));
        assert!(unused(json!({ "fs": [{ "glob": "/**/app.env", "modes": ["write"] }] })), "control: another mode");
        assert!(unused(json!({ "fs": [{ "glob": "/etc/**", "modes": ["read"] }] })), "control: a prefix the path cannot reach");
        assert!(unused(json!({ "fs": [{ "glob": "/srv/orb", "modes": ["read"] }] })), "control: a grant above the root names no file under it");
        assert!(unused(json!({ "anchored": { "fs": [{ "anchor": "cwd", "glob": "**/*.lolo", "modes": ["write"] }] } })), "control: anchored, another mode");
    }

    #[test]
    fn anchored_calls_are_covered_by_anchored_grants() {
        let grant =
            json!({"anchored": {"fs": [{"anchor": "cwd", "glob": "docs/**", "modes": ["read"]}]}});
        let read = |path: serde_json::Value| json!([["os/read-file", {"anchor": "cwd", "path": path}, {"emit": {"success": "INIT"}}]]);
        assert!(one(grant.clone(), read(json!("docs/Almadar_Gaps.md"))).is_empty());
        assert!(one(
            grant.clone(),
            read(json!(["str/concat", "docs/", "@entity.id"]))
        )
        .is_empty());
        let outside = one(grant.clone(), read(json!("src/a.rs")));
        assert!(
            has(&outside, OsGrantFindingCode::Missing)
                && unused_final(grant.clone(), read(json!("src/a.rs"))),
            "control"
        );
        assert!(
            has(
                &one(grant, json!([["os/read-file", "/docs/a.md"]])),
                OsGrantFindingCode::Missing
            ),
            "control: plain path"
        );
        let bad = one(
            json!({"anchored": {"fs": [{"anchor": "cwd", "glob": "/abs/**", "modes": ["read"]}]}}),
            read(json!("a")),
        );
        assert!(has(&bad, OsGrantFindingCode::EntryInvalid));
        let narrow = json!({"anchored": {"fs": [{"anchor": "cwd", "glob": "**/*.lolo", "modes": ["read"]}]}});
        let computed = json!([["os/read-file", {"anchor": "cwd", "path": "@payload.path"}]]);
        assert!(one(narrow, computed.clone()).is_empty());
        let other = json!({"anchored": {"fs": [{"anchor": "exe-dir", "glob": "**/*.lolo", "modes": ["read"]}]}});
        assert!(
            has(&one(other, computed), OsGrantFindingCode::Missing),
            "control"
        );
        let net = json!({"anchored": {"net": [{"host": {"anchor": {"env": "HOST"}}, "port": {"anchor": {"env": "PORT"}}, "kinds": ["listen"]}]}});
        let listen =
            json!([["os/tcp-listen", {"anchor": {"env": "HOST"}}, {"anchor": {"env": "PORT"}}]]);
        assert!(one(net.clone(), listen).is_empty());
        assert!(
            has(
                &one(net, json!([["os/tcp-listen", "0.0.0.0", 8080]])),
                OsGrantFindingCode::Missing
            ),
            "control"
        );
    }

    #[test]
    fn a_deferred_anchored_path_uses_a_grant_only_through_its_leading_literal_prefix() {
        let grant =
            json!({"anchored": {"fs": [{"anchor": "cwd", "glob": "docs/**", "modes": ["read"]}]}});
        let knobs = json!({
            "a": { "type": "string", "default": "x" },
            "b": { "type": "string", "default": "y" }
        });
        let run = |path: serde_json::Value| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Orders",
                        grant.clone(),
                        None,
                        json!([["os/read-file", {"anchor": "cwd", "path": path}]]),
                        knobs.clone(),
                    )],
                ),
                OsGrantPass::Written,
            )
        };
        for path in [
            json!(["str/concat", "@config.a", "@config.b"]),
            json!(["str/concat", "@config.a", "/", "@config.b"]),
            json!("@config.a"),
        ] {
            let found = run(path.clone());
            assert!(
                found.is_empty(),
                "{path}: no resolved prefix is neither a use nor a miss, and the grant stays reachable: {found:?}"
            );
        }
        for path in [
            json!("docs/a.md"),
            json!(["str/concat", "docs/", "@config.a"]),
            json!(["str/concat", "docs/", "@config.a", "/x/", "@config.b"]),
        ] {
            assert!(run(path.clone()).is_empty(), "control {path}");
        }
        let outside = run(json!(["str/concat", "src/", "@config.a"]));
        let outside_final = final_of(
            grant.clone(),
            None,
            json!([["os/read-file", {"anchor": "cwd", "path": ["str/concat", "src/", "@config.a"]}]]),
            knobs.clone(),
        );
        assert!(
            has(&outside, OsGrantFindingCode::Missing) && has(&outside_final, OsGrantFindingCode::Unused),
            "control: a literal prefix outside the grant is missing"
        );
        let computed = run(json!(["str/concat", "@payload.a", "@payload.b"]));
        assert!(computed.is_empty(), "control: a non-config computed path stays the anchor tree");
    }

    #[test]
    fn a_config_fed_anchored_dir_is_deferred_in_the_written_pass_and_decided_in_the_final_pass() {
        let grant = json!({"anchored": {"fs": [{"anchor": "cwd", "glob": ".orb/rows/**", "modes": ["read", "write"]}]}});
        let effects = json!([
            ["os/read-file", {"anchor": "cwd", "path": ["str/concat", "@config.dir", "@entity.fileName", ".json"]}],
            ["os/write-file", {"anchor": "cwd", "path": "@config.dir"}, "x"]
        ]);
        let run = |dir: &str, pass: OsGrantPass, effects: serde_json::Value| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Orders",
                        grant.clone(),
                        None,
                        effects,
                        json!({ "dir": { "type": "string", "default": dir } }),
                    )],
                ),
                pass,
            )
        };
        let written = run(".orb/rows/", OsGrantPass::Written, effects.clone());
        assert!(written.is_empty(), "deferred calls can reach the grant: {written:?}");
        let covered = run(".orb/rows/", OsGrantPass::Final, effects.clone());
        assert!(covered.is_empty(), "{covered:?}");
        let outside = run("src/", OsGrantPass::Final, effects.clone());
        assert!(
            outside
                .iter()
                .any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "{outside:?}"
        );
        let elsewhere = json!([["os/read-file", {"anchor": "cwd", "path": ["str/concat", "src/", "@config.dir"]}]]);
        let unreachable = run(".orb/rows/", OsGrantPass::Written, elsewhere.clone());
        let unreachable_final = run(".orb/rows/", OsGrantPass::Final, elsewhere);
        assert!(
            has(&unreachable_final, OsGrantFindingCode::Unused) && has(&unreachable, OsGrantFindingCode::Missing),
            "control: a deferred call whose literal prefix is outside the grant cannot reach it"
        );
        let wrong_mode = json!([["os/remove", {"anchor": "cwd", "path": "@config.dir"}]]);
        assert!(
            has(&run(".orb/rows/", OsGrantPass::Final, wrong_mode), OsGrantFindingCode::Unused),
            "control: a deferred call needing a mode the grant lacks cannot reach it"
        );
        let idle = run(".orb/rows/", OsGrantPass::Final, json!([]));
        assert!(has(&idle, OsGrantFindingCode::Unused), "control: no call at all");
    }

    fn run_final(grant: serde_json::Value, effects: serde_json::Value, config: serde_json::Value) -> Vec<OsGrantFinding> {
        final_of(grant, None, effects, config)
    }

    #[test]
    fn an_object_merge_over_a_knob_is_decided_by_the_knob_value_in_the_finished_pass() {
        let grant = json!({"anchored": {"fs": [{"anchor": "cwd", "glob": "work/**", "modes": ["read"]}]}});
        let effects = json!([["os/read-file", ["object/merge", "@config.root", {"path": "work/a.txt"}]]]);
        let root = |anchor: &str| json!({ "root": { "type": "object", "default": {"anchor": anchor, "path": "."} } });
        let covered = run_final(grant.clone(), effects.clone(), root("cwd"));
        assert!(!covered.iter().any(|f| f.code == OsGrantFindingCode::TargetNotStatic), "{covered:?}");
        assert!(covered.is_empty(), "{covered:?}");
        let other = run_final(grant, effects, root("exe-dir"));
        assert!(has(&other, OsGrantFindingCode::Missing), "control: another anchor is not covered: {other:?}");
    }

    #[test]
    fn a_grant_a_guest_open_uses_is_not_unused() {
        let grant = json!({"kernel": [{"target": "guest", "kinds": ["spawn", "declared", "program"]}]});
        let open = json!([["program/open", "App", {"declared": true, "program": true}]]);
        assert!(run_final(grant.clone(), open, json!({})).is_empty());
        let idle = run_final(grant, json!([]), json!({}));
        assert!(has(&idle, OsGrantFindingCode::Unused), "control: no call at all");
    }

    // G-CROSS-598: a guest open whose options ask for grants is missing the guest grant when none covers it.
    #[test]
    fn a_guest_open_without_the_guest_grant_is_missing() {
        let open = json!([["program/open", "App", {"declared": true, "program": true}]]);
        let bare = run_final(json!(null), open.clone(), json!({}));
        let missing: Vec<_> = bare.iter().filter(|f| f.code == OsGrantFindingCode::Missing).collect();
        assert!(missing.iter().all(|f| f.call.as_deref() == Some("program/open")), "{bare:?}");
        assert!(missing.iter().any(|f| f.grant.as_deref() == Some("kernel: { \"guest\": [spawn] }")), "{bare:?}");
        let grant = json!({"kernel": [{"target": "guest", "kinds": ["spawn", "declared", "program"]}]});
        assert!(!has(&run_final(grant, open, json!({})), OsGrantFindingCode::Missing), "control: the guest grant covers it");
        let plain = json!([["program/open", "App", {"route": "/"}]]);
        assert!(!has(&run_final(json!(null), plain, json!({})), OsGrantFindingCode::Missing), "control: options that ask for no grant need none");
        let computed = json!([["program/open", "App", "@payload.options"]]);
        assert!(!has(&run_final(json!(null), computed, json!({})), OsGrantFindingCode::Missing), "control: computed options are not decided here");
    }

    fn trace_reads() -> [(&'static str, serde_json::Value); 2] {
        [
            ("program/live", json!([["program/live", { "kind": "trace", "traits": ["OrdersRunner"] }, { "key": "t" }]])),
            ("program/inputs", json!([["program/inputs", { "trace": 1 }]])),
        ]
    }

    // EXEC-BOUND-7: a literal trace read needs the proc introspect read grant.
    #[test]
    fn a_trace_read_without_the_introspect_grant_is_missing() {
        for (call, effects) in trace_reads() {
            let found = final_of(json!(null), None, effects, json!({}));
            assert!(
                found.iter().any(|f| f.code == OsGrantFindingCode::Missing && f.call.as_deref() == Some(call) && f.grant.as_deref() == Some("proc: { \"introspect\": [read] }")),
                "{found:?}"
            );
        }
    }

    #[test]
    fn control_a_granted_trace_read_or_a_read_of_no_trace_misses_no_grant() {
        let grants = json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] });
        for (_, effects) in trace_reads() {
            let found = final_of(grants.clone(), None, effects, json!({}));
            assert!(!has(&found, OsGrantFindingCode::Missing) && !has(&found, OsGrantFindingCode::Unused), "{found:?}");
        }
        let other = json!([["program/live", { "kind": "guest" }, { "key": "t" }], ["program/inputs", { "stats": true }]]);
        let found = final_of(json!(null), None, other, json!({}));
        assert!(!found.iter().any(|f| f.grant.as_deref() == Some("proc: { \"introspect\": [read] }")), "{found:?}");
    }

    #[test]
    fn an_env_grant_a_credential_names_is_not_unused() {
        let grant = json!({"env": ["OPEN_ROUTER_API_KEY"]});
        let send = json!([["emit", "ASK", {"auth": {"credential": "OPEN_ROUTER_API_KEY"}}]]);
        assert!(run_final(grant.clone(), send, json!({})).is_empty());
        let other = json!([["emit", "ASK", {"auth": {"credential": "OTHER"}}]]);
        assert!(has(&run_final(grant, other, json!({})), OsGrantFindingCode::Unused), "control: another credential");
    }

    #[test]
    fn an_arena_grant_is_used_by_an_arena_made_with_a_capacity_the_call_does_not_state() {
        let grant = json!({"mem": [{"target": "arena:1024", "kinds": ["create"]}]});
        let make = json!([["mem/submit", [{ "arena-new": { "kind": "bump", "capacity": "@payload.bytes" } }]]]);
        let found = run_final(grant, make, json!({}));
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
    }

    #[test]
    fn an_env_named_net_grant_covers_a_host_chosen_per_call_at_its_port() {
        let allowed = OsGrants {
            anchored: AnchoredGrants {
                net: vec![AnchoredNetGrant {
                    host: NetPart::Anchor(GrantAnchor::Env("EMULATOR_HOST".into())),
                    port: NetPart::Literal("8080".into()),
                    kinds: vec![NetKind::Tcp],
                }],
                ..AnchoredGrants::default()
            },
            ..OsGrants::default()
        };
        assert!(allowed.net_pattern_allows(8080, &[NetKind::Tcp]));
        assert!(!allowed.net_pattern_allows(9090, &[NetKind::Tcp]), "control: another port");
        assert!(!allowed.net_pattern_allows(8080, &[NetKind::Udp]), "control: another kind");
    }

    #[test]
    fn the_finished_pass_decides_a_config_fed_anchored_spawn_cwd_by_its_value() {
        let grant = json!({
            "exec": ["git"],
            "anchored": {"fs": [{"anchor": "cwd", "glob": "work/**", "modes": ["read"]}]}
        });
        let spawn = json!([["os/spawn", "git", [], {"cwd": {"anchor": "cwd", "path": "@config.dir"}}]]);
        let run = |dir: &str, pass: OsGrantPass, effects: serde_json::Value| {
            findings(
                &program(
                    json!(null),
                    vec![orbital("Orders", grant.clone(), None, effects, json!({ "dir": { "type": "string", "default": dir } }))],
                ),
                pass,
            )
        };
        let covered = run("work/a", OsGrantPass::Final, spawn.clone());
        assert!(covered.is_empty(), "{covered:?}");
        let outside = run("src/a", OsGrantPass::Final, spawn.clone());
        assert!(
            outside.iter().any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "{outside:?}"
        );
        let literal = json!([["os/spawn", "git", [], {"cwd": {"anchor": "cwd", "path": "src/a"}}]]);
        assert!(
            has(&run("work/a", OsGrantPass::Written, literal), OsGrantFindingCode::Missing),
            "control: a literal anchored cwd outside the grant is missing"
        );
        let concat = json!([["os/spawn", "git", [], {"cwd": {"anchor": "cwd", "path": ["str/concat", "@config.dir", "@entity.name"]}}]]);
        assert!(run("work/a/", OsGrantPass::Final, concat.clone()).is_empty(), "a concat cwd under the grant is covered");
        assert!(has(&run("src/a/", OsGrantPass::Final, concat), OsGrantFindingCode::Missing));
        let lost = findings(
            &program(json!(null), vec![orbital("Orders", grant.clone(), None, spawn, json!({}))]),
            OsGrantPass::Final,
        );
        assert!(
            lost.iter().any(|f| f.via == Some(OsGrantVia::ConfigUnresolvable)),
            "edge: a knob with no value is not static: {lost:?}"
        );
    }

    #[test]
    fn the_finished_pass_decides_a_config_prefix_by_its_value() {
        let run = |root: &str| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Orders",
                        read_data(),
                        None,
                        json!([["os/read-file", ["str/concat", "@config.root", "/", "@entity.id"]]]),
                        json!({ "root": { "type": "string", "default": root } }),
                    )],
                ),
                OsGrantPass::Final,
            )
        };
        assert!(run("/data").is_empty(), "under the grant is covered");
        let outside = run("/etc");
        assert!(
            outside
                .iter()
                .any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "{outside:?}"
        );
    }

    // G-CROSS-764: a kv store named by a knob whose value is the empty string names no store (a grant cannot be
    // written for "", ORB_OS_GRANT_ENTRY_INVALID), so the finished program needs no kv grant for it.
    #[test]
    fn a_config_fed_kv_store_that_is_empty_needs_no_grant_in_the_finished_program() {
        let run = |pool: &str| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Client",
                        json!(null),
                        None,
                        json!([["kv/delete", "@config.pool", "k"]]),
                        json!({ "pool": { "type": "string", "default": pool } }),
                    )],
                ),
                OsGrantPass::Final,
            )
        };
        let empty = run("");
        assert!(empty.is_empty(), "an empty store name is no store: {empty:?}");
        let named = run("sockets");
        assert!(
            named
                .iter()
                .any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "control: a named store the orbital does not grant is missing: {named:?}"
        );
    }

    #[test]
    fn a_knob_fed_exec_target_is_deferred_to_the_composer_in_the_written_pass() {
        let picked = |tail: serde_json::Value| {
            json!([["os/spawn", ["array/nth", tail, "@entity.cmdCursor"], "@entity.argv", {}]])
        };
        let knob = json!(["let", [["knob_commands", ["list", "echo"], "<declared type>"]], "@knob_commands"]);
        let deferred = one(json!(null), picked(knob.clone()));
        assert!(deferred.is_empty(), "{deferred:?}");
        let covered = one(json!(null), picked(json!("@config.commands")));
        assert!(covered.is_empty(), "control: the bare knob read stays deferred: {covered:?}");
        let literal = one(json!(null), json!([["os/spawn", "echo", []]]));
        assert!(has(&literal, OsGrantFindingCode::Missing), "control: a literal target needs the atom's grant");
        let literal_pick = one(
            json!(null),
            json!([["os/spawn", ["array/nth", ["list", "echo"], "@entity.cmdCursor"], []]]),
        );
        assert!(has(&literal_pick, OsGrantFindingCode::Missing), "control: a literal list in the atom needs the grant");
    }

    #[test]
    fn the_finished_pass_checks_a_knob_fed_exec_target_against_the_composers_grant() {
        let effects = json!([["os/spawn", ["array/nth", "@config.commands", "@entity.cmdCursor"], "@entity.argv", {}]]);
        let knob = |default: serde_json::Value| json!({ "commands": { "type": "array", "default": default } });
        let run = |grants: serde_json::Value, default: serde_json::Value| {
            final_of(grants, None, effects.clone(), knob(default))
        };
        assert!(
            !has(&run(json!({ "exec": ["gh"] }), json!(["gh"])), OsGrantFindingCode::Missing),
            "the call-site value is granted by the composer"
        );
        let ungranted = run(json!(null), json!(["gh"]));
        assert!(
            ungranted
                .iter()
                .any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "{ungranted:?}"
        );
        let default_only = run(json!({ "exec": ["gh"] }), json!(["echo"]));
        assert!(
            default_only
                .iter()
                .any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "a left default must be granted too: {default_only:?}"
        );
        assert!(!has(&run(json!({ "exec": ["echo"] }), json!(["echo"])), OsGrantFindingCode::Missing));
    }

    fn knob_let(literal: serde_json::Value) -> serde_json::Value {
        json!(["let", [["knob_k", literal, "<declared type>"]], "@knob_k"])
    }

    #[test]
    fn a_let_wrapped_scalar_knob_host_is_deferred_when_written_and_checked_through_the_let_when_finished() {
        let connect = |host: &str, port: u16| {
            json!([["os/tcp-connect", knob_let(json!(host)), knob_let(json!(port)), {}]])
        };
        let net = |target: &str| json!({ "net": [{ "target": target, "kinds": ["tcp"] }] });
        let written = one(json!(null), connect("api.example.test", 80));
        assert!(written.is_empty(), "{written:?}");
        let literal = one(json!(null), json!([["os/tcp-connect", "api.example.test", 80, {}]]));
        assert!(has(&literal, OsGrantFindingCode::Missing), "control: a literal host needs the atom's grant");
        let bare = || json!({ "commands": { "type": "string", "default": "x" } });
        let ungranted = final_of(json!(null), None, connect("api.example.test", 80), bare());
        assert!(
            ungranted.iter().any(|f| f.code == OsGrantFindingCode::Missing && f.via == Some(OsGrantVia::Config)),
            "{ungranted:?}"
        );
        let granted = final_of(net("api.example.test:80"), None, connect("api.example.test", 80), json!({}));
        assert!(!has(&granted, OsGrantFindingCode::Missing), "{granted:?}");
        let other_port = final_of(net("api.example.test:80"), None, connect("api.example.test", 8080), json!({}));
        assert!(has(&other_port, OsGrantFindingCode::Missing), "control: the value decides, not the host name");
    }

    #[test]
    fn a_dynamic_host_with_a_let_wrapped_knob_port_is_covered_by_the_pattern_grant_at_that_port() {
        let connect = |port: u16| json!([["os/tcp-connect", "@payload.host", knob_let(json!(port)), {}]]);
        let covered = one(net_pattern("*.example.com:443"), connect(443));
        assert!(covered.is_empty(), "written: {covered:?}");
        let finished = final_of(net_pattern("*.example.com:443"), None, connect(443), json!({}));
        assert!(!has(&finished, OsGrantFindingCode::Missing), "final: {finished:?}");
        assert!(!has(&finished, OsGrantFindingCode::TargetNotStatic), "final: {finished:?}");
        let none = final_of(json!(null), None, connect(443), json!({}));
        assert!(has(&none, OsGrantFindingCode::Missing), "control: no pattern grant: {none:?}");
        let other = final_of(net_pattern("*.example.com:80"), None, connect(443), json!({}));
        assert!(has(&other, OsGrantFindingCode::Missing), "control: pattern at another port: {other:?}");
    }

    #[test]
    fn the_finished_pass_checks_every_element_of_a_let_wrapped_knob_list() {
        let picked = |list: serde_json::Value| {
            json!([["os/spawn", ["array/nth", knob_let(list), "@entity.cmdCursor"], "@entity.argv", {}]])
        };
        let run = |grants: serde_json::Value, list: serde_json::Value| {
            final_of(grants, None, picked(list), json!({}))
        };
        assert!(!has(&run(json!({ "exec": ["gh", "git"] }), json!(["list", "gh", "git"])), OsGrantFindingCode::Missing));
        let one_short = run(json!({ "exec": ["gh"] }), json!(["list", "gh", "git"]));
        let missing: Vec<_> = one_short.iter().filter(|f| f.code == OsGrantFindingCode::Missing).collect();
        assert_eq!(missing.len(), 1, "{one_short:?}");
        assert_eq!(missing[0].entry.as_deref(), Some("exec \"git\""));
        assert_eq!(missing[0].via, Some(OsGrantVia::Config));
        assert!(has(&run(json!(null), json!(["list", "gh"])), OsGrantFindingCode::Missing), "control: no composer grant");
    }

    #[test]
    fn the_finished_pass_checks_every_value_a_config_target_can_take() {
        let knob = json!({ "cmd": { "type": "string", "default": "git" } });
        let run = |grants: serde_json::Value, config: serde_json::Value| {
            findings(
                &program(
                    json!(null),
                    vec![orbital(
                        "Orders",
                        grants,
                        None,
                        json!([["os/spawn", "@config.cmd", []]]),
                        config,
                    )],
                ),
                OsGrantPass::Final,
            )
        };
        assert!(run(json!({ "exec": ["git"] }), knob.clone()).is_empty());
        let missing = run(json!({ "exec": ["ls"] }), knob);
        let f = missing
            .iter()
            .find(|f| f.code == OsGrantFindingCode::Missing)
            .expect("missing");
        assert_eq!(f.via, Some(OsGrantVia::Config));
        let lost = run(json!(null), json!({}));
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].code, OsGrantFindingCode::TargetNotStatic);
        assert_eq!(lost[0].via, Some(OsGrantVia::ConfigUnresolvable));
    }

    fn stamped() -> serde_json::Value {
        json!({ "net": [{ "target": "openrouter.ai:443", "kinds": ["tcp"] }], "env": ["AUTH_ISSUER_HOST"] })
    }

    fn pruned(orbitals: Vec<serde_json::Value>, authored: &[(&str, serde_json::Value)]) -> OrbitalSchema {
        let mut schema = program(json!(null), orbitals);
        let written = authored
            .iter()
            .map(|(name, grants)| (name.to_string(), from_json_value(&grants).expect("grants")))
            .collect();
        prune_composed_unused_grants(&mut schema, &written).expect("table");
        schema
    }

    fn grants_of<'a>(schema: &'a OrbitalSchema, name: &str) -> Option<&'a OsGrants> {
        schema.orbitals.iter().find(|o| o.name == name).and_then(|o| o.os_grants.as_ref())
    }

    // G-ORBITAL-CORE-165: a composed gpu grant stays whole on an orbital whose submit builds its command list from data.
    #[test]
    fn a_composed_gpu_grant_stays_whole_where_the_submitted_commands_are_computed() {
        let gpu = json!({ "gpu": [{ "target": "device:16777216", "kinds": ["open", "compute", "readback"] }] });
        let calls = |commands: serde_json::Value| json!([["gpu/device-open", 16777216], ["gpu/submit", "@entity.device", commands]]);
        let kinds = |commands: serde_json::Value| -> serde_json::Value {
            let schema = pruned(vec![orbital("Vortex", gpu.clone(), None, calls(commands), json!({}))], &[]);
            serde_json::to_value(grants_of(&schema, "Vortex").expect("a gpu grant").gpu.clone()).expect("gpu")
        };
        assert_eq!(kinds(json!("@entity.commands")), json!([{ "target": "device:16777216", "kinds": ["open", "compute", "readback"] }]));
        assert_eq!(
            kinds(json!(["array/concat", [{ "compute": {} }], ["if", false, [{ "read": {} }], []]])),
            json!([{ "target": "device:16777216", "kinds": ["open", "compute", "readback"] }]),
            "the fluid demos' shape: a list built by array/concat"
        );
        assert_eq!(
            kinds(json!([{ "compute": {} }])),
            json!([{ "target": "device:16777216", "kinds": ["open", "compute"] }]),
            "control: a literal command list keeps only what it names"
        );
    }

    fn needs_runs_during(run: impl FnOnce()) -> usize {
        use crate::os_grants::NEEDS_RUNS;
        let before = NEEDS_RUNS.with(|runs| runs.get());
        run();
        NEEDS_RUNS.with(|runs| runs.get()) - before
    }

    #[test]
    fn prune_runs_no_analysis_when_no_orbital_declares_grants() {
        let call = json!([["os/getenv", "AUTH_ISSUER_HOST"]]);
        let runs = needs_runs_during(|| {
            let schema = pruned(vec![orbital("Bare", json!(null), None, call.clone(), json!({}))], &[]);
            assert!(grants_of(&schema, "Bare").is_none());
        });
        assert_eq!(runs, 0, "nothing to prune, nothing analysed");
        let unpruned = program(json!(null), vec![orbital("Bare", json!(null), None, call.clone(), json!({}))]);
        let pruned_schema = pruned(vec![orbital("Bare", json!(null), None, call, json!({}))], &[]);
        assert_eq!(
            findings(&pruned_schema, OsGrantPass::Final),
            findings(&unpruned, OsGrantPass::Final),
            "control: the early return leaves the final findings as they were"
        );
    }

    #[test]
    fn prune_analyses_once_when_an_orbital_declares_grants_and_findings_are_unchanged() {
        let call = json!([["os/getenv", "AUTH_ISSUER_HOST"]]);
        let runs = needs_runs_during(|| {
            let schema = pruned(vec![orbital("Holder", stamped(), None, call.clone(), json!({}))], &[]);
            assert_eq!(grants_of(&schema, "Holder").expect("kept").env, vec!["AUTH_ISSUER_HOST".to_string()]);
        });
        assert_eq!(runs, 1);
        let unused = program(json!(null), vec![orbital("Idle", stamped(), None, json!([]), json!({}))]);
        assert!(has(&findings(&unused, OsGrantPass::Final), OsGrantFindingCode::Unused), "an unused grant is still reported");
    }

    #[test]
    fn prune_analyses_no_trait_body_without_a_grant_relevant_call() {
        use crate::os_grants::TRAIT_BODIES_ANALYSED;
        let count = |orbitals: Vec<serde_json::Value>| {
            let before = TRAIT_BODIES_ANALYSED.with(|runs| runs.get());
            let schema = pruned(orbitals, &[]);
            (TRAIT_BODIES_ANALYSED.with(|runs| runs.get()) - before, schema)
        };
        let inert: Vec<_> = (0..20).map(|n| orbital(&format!("Idle{n}"), stamped(), None, json!([["set", "@entity.x", 1]]), json!({}))).collect();
        let (bodies, schema) = count(inert);
        assert_eq!(bodies, 0, "no os call, no body analysed");
        assert!(grants_of(&schema, "Idle0").is_none(), "the unused composed grant is still pruned");
        let (bodies, schema) = count(vec![orbital("Holder", stamped(), None, json!([["os/getenv", "AUTH_ISSUER_HOST"]]), json!({}))]);
        assert_eq!(bodies, 1, "control: an os call is analysed");
        assert_eq!(grants_of(&schema, "Holder").expect("kept").env, vec!["AUTH_ISSUER_HOST".to_string()]);
    }

    // EXEC-GRANTS-2: a grant composition copied onto an orbital stays only where a call of that orbital uses it.
    #[test]
    fn a_composed_grant_lands_only_on_the_orbital_whose_call_uses_it() {
        let call = json!([["os/getenv", "AUTH_ISSUER_HOST"]]);
        let schema = pruned(
            vec![
                orbital("Holder", stamped(), None, call, json!({})),
                orbital("Bystander", stamped(), None, json!([]), json!({})),
            ],
            &[],
        );
        let holder = grants_of(&schema, "Holder").expect("the holder keeps its grant");
        assert_eq!(holder.env, vec!["AUTH_ISSUER_HOST".to_string()], "control: the call's grant stays");
        assert!(holder.net.is_empty(), "the holder's unused vendor grant goes");
        assert!(grants_of(&schema, "Bystander").is_none(), "the bystander holds no grant");
        assert!(
            !has(&findings(&schema, OsGrantPass::Final), OsGrantFindingCode::Unused),
            "the pruned program has no unused grant"
        );
    }

    #[test]
    fn two_orbitals_that_both_hold_calls_each_keep_their_own_grant() {
        let env = json!([["os/getenv", "AUTH_ISSUER_HOST"]]);
        let net = json!([["os/tcp-connect", "openrouter.ai", 443]]);
        let schema = pruned(
            vec![
                orbital("A", stamped(), None, env, json!({})),
                orbital("B", stamped(), None, net, json!({})),
            ],
            &[],
        );
        let (a, b) = (grants_of(&schema, "A").expect("A"), grants_of(&schema, "B").expect("B"));
        assert_eq!((a.env.len(), a.net.len()), (1, 0));
        assert_eq!((b.env.len(), b.net.len()), (0, 1));
    }

    #[test]
    fn a_grant_the_program_wrote_on_an_orbital_stays_so_the_unused_finding_still_reports_it() {
        let schema = pruned(
            vec![orbital("Staff", stamped(), None, json!([]), json!({}))],
            &[("Staff", json!({ "env": ["AUTH_ISSUER_HOST"] }))],
        );
        let staff = grants_of(&schema, "Staff").expect("authored entry kept");
        assert_eq!(staff.env.len(), 1);
        assert!(staff.net.is_empty(), "the composed vendor grant still goes");
        assert!(has(&findings(&schema, OsGrantPass::Final), OsGrantFindingCode::Unused));
    }

    #[test]
    fn a_composed_sys_grant_stays_only_where_a_call_may_use_it() {
        let sys = || json!({ "sys": ["self-signal"] });
        let kill = json!([["os/kill", "@entity.pid", "TERM"]]);
        let used = pruned(vec![orbital("Restarter", sys(), None, kill, json!({}))], &[]);
        assert_eq!(grants_of(&used, "Restarter").map(|g| g.sys.len()), Some(1));
        let idle = pruned(vec![orbital("Restarter", sys(), None, json!([]), json!({}))], &[]);
        assert!(grants_of(&idle, "Restarter").is_none());
    }

    // EXEC-CONC-6: `os/kill` of the program's own pid needs `sys: [self-signal]`; the pid is data, so the call may use it.
    #[test]
    fn os_kill_of_a_pid_held_in_data_uses_the_self_signal_grant() {
        let sys = json!({ "sys": ["self-signal"] });
        let restart = json!([["os/pid"], ["os/kill", "@entity.pid", "TERM"]]);
        assert!(!unused_final(sys.clone(), restart.clone()));
        assert!(!has(&final_of(sys, None, restart.clone(), json!({})), OsGrantFindingCode::Missing));
        assert!(
            final_of(json!(null), None, restart, json!({})).is_empty(),
            "a kill of a spawned child needs no grant, so none is reported missing"
        );
    }

    #[test]
    fn a_self_signal_grant_with_no_os_kill_is_unused() {
        let sys = json!({ "sys": ["self-signal"] });
        assert!(unused_final(sys.clone(), json!([["os/pid"]])));
        assert!(unused_final(sys, json!([])));
    }

    #[test]
    fn os_kill_of_a_literal_pid_does_not_use_the_self_signal_grant() {
        assert!(unused_final(json!({ "sys": ["self-signal"] }), json!([["os/kill", 4242, "TERM"]])));
    }


    fn unused_entries(found: &[OsGrantFinding]) -> Vec<&str> {
        found.iter().filter(|f| f.code == OsGrantFindingCode::Unused).filter_map(|f| f.entry.as_deref()).collect()
    }

    #[test]
    fn a_recursive_mkdir_uses_create_on_each_ancestor_of_its_target() {
        let grants = json!({"anchored": {"fs": [
            {"anchor": {"env": "HOME"}, "glob": ".almadar", "modes": ["create"]},
            {"anchor": {"env": "HOME"}, "glob": ".almadar/slides", "modes": ["create"]},
            {"anchor": {"env": "HOME"}, "glob": ".other", "modes": ["create"]},
            {"anchor": {"env": "HOME"}, "glob": ".almadar/slides/chrome", "modes": ["create"]}
        ]}});
        let target = json!({"anchor": {"env": "HOME"}, "path": ".almadar/slides/chrome"});
        let found = final_of(grants.clone(), None, json!([["os/mkdir", target.clone(), true]]), json!({}));
        let unused = unused_entries(&found);
        assert!(unused.len() == 1 && unused[0].contains(".other"), "{unused:?}");
        let flat = final_of(grants.clone(), None, json!([["os/mkdir", target.clone()]]), json!({}));
        assert!(unused_entries(&flat).iter().any(|e| e.contains("\".almadar\"")), "control: a flat mkdir uses only its target: {flat:?}");
        let absolute = final_of(
            json!({"fs": [{"glob": "/data", "modes": ["create"]}, {"glob": "/data/a/b", "modes": ["create"]}, {"glob": "/etc", "modes": ["create"]}]}),
            None,
            json!([["os/mkdir", "/data/a/b", true]]),
            json!({}),
        );
        let unused = unused_entries(&absolute);
        assert!(unused.len() == 1 && unused[0].contains("/etc"), "{unused:?}");
    }

    #[test]
    fn a_knob_fed_write_target_possibly_creates() {
        let knob = json!({ "cachePath": { "type": "string", "default": "/data/cache.json" } });
        let grants = json!({"fs": [{"glob": "/data/**", "modes": ["write", "create"]}]});
        for effects in [
            json!([["os/write-file", "@config.cachePath", "x"]]),
            json!([["os/append-file", "@config.cachePath", "x"]]),
            json!([["os/copy", "/data/a", "@config.cachePath"]]),
        ] {
            let found = final_of(grants.clone(), None, effects, knob.clone());
            assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
        }
        let elsewhere = json!({"fs": [{"glob": "/data/**", "modes": ["write"]}, {"glob": "/other/**", "modes": ["create"]}]});
        let found = final_of(elsewhere, None, json!([["os/write-file", "@config.cachePath", "x"]]), knob.clone());
        let unused = unused_entries(&found);
        assert!(unused.len() == 1 && unused[0].contains("/other"), "control: a create grant elsewhere stays unused: {unused:?}");
        let reads = final_of(json!({"fs": [{"glob": "/data/**", "modes": ["create"]}]}), None, json!([["os/read-file", "@config.cachePath"]]), knob);
        assert!(has(&reads, OsGrantFindingCode::Unused), "control: a read never creates: {reads:?}");
    }

    #[test]
    fn a_declared_guest_open_uses_the_fs_env_and_net_entries_of_its_opener() {
        let grants = json!({
            "kernel": [{"target": "guest", "kinds": ["spawn", "declared"]}],
            "env": ["PERSONA_OWNS"],
            "fs": [{"glob": "/data/**", "modes": ["read"]}],
            "anchored": {"fs": [{"anchor": "cwd", "glob": "**/*.lolo", "modes": ["read"]}]}
        });
        let declared = json!([["program/open", "App", {"declared": true}]]);
        let found = final_of(grants.clone(), None, declared, json!({}));
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
        let route = json!([["program/open", "App", {"route": "/"}]]);
        let found = final_of(grants.clone(), None, route, json!({}));
        let unused = unused_entries(&found);
        assert!(unused.iter().any(|e| e.contains("PERSONA_OWNS")) && unused.iter().any(|e| e.contains("/data/")), "control: no declared open: {found:?}");
        let idle = final_of(grants, None, json!([]), json!({}));
        assert!(has(&idle, OsGrantFindingCode::Unused), "control: no call at all");
    }

    // EXEC-CONC-7: a declared guest's grants are narrowed to its opener's, so the opener's `mem` and `exec` entries are
    // used through the ceiling as `fs`, `env` and `net` are.
    #[test]
    fn a_declared_guest_open_uses_the_mem_and_exec_entries_of_its_opener() {
        let grants = json!({
            "kernel": [{"target": "guest", "kinds": ["spawn", "declared"]}],
            "exec": ["git"],
            "mem": [{"target": "arena:4096", "kinds": ["create"]}]
        });
        let declared = json!([["program/open", "App", {"declared": true}]]);
        let found = final_of(grants.clone(), None, declared, json!({}));
        assert!(!has(&found, OsGrantFindingCode::Unused), "{found:?}");
        let route = json!([["program/open", "App", {"route": "/"}]]);
        let found = final_of(grants, None, route, json!({}));
        let unused = unused_entries(&found);
        assert!(unused.iter().any(|e| e.contains("git")) && unused.iter().any(|e| e.contains("arena")), "control: no declared open leaves both unused: {found:?}");
    }

    // G-CROSS-1128: what the inline phase stamped as needed behind a knob-gated guard counts as used, and a grant
    // no stamp and no call names is still unused.
    #[test]
    fn a_stamped_knob_gated_need_keeps_its_grant_used_under_a_statically_false_guard() {
        let call = json!([["os/getenv", "GATED_VAR", {"emit": {"success": "INIT", "failure": "INIT"}}]]);
        let bare = json!({"env": ["GATED_VAR", "NEVER_CALLED"]});
        let found = final_of(bare, Some(json!(false)), call.clone(), json!({}));
        assert_eq!(unused_entries(&found).len(), 2, "control: a dead guard with no stamp leaves both unused: {found:?}");
        let stamped = json!({"env": ["GATED_VAR", "NEVER_CALLED"], "configGated": [{"need": {"need": "env", "name": "GATED_VAR"}, "knobs": ["on"]}]});
        let found = final_of(stamped, Some(json!(false)), call, json!({}));
        let unused = unused_entries(&found);
        assert!(unused.len() == 1 && unused[0].contains("NEVER_CALLED"), "only the grant no call names is unused: {found:?}");
    }

    #[test]
    fn a_knob_guarded_transition_names_its_knob_in_the_stamp() {
        let trait_def: orbital_core_base::schema::TraitDefinition = from_json_value(&json!({
            "name": "Gated", "linkedEntity": "Widget",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "LOAD" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "LOAD", "guard": ["and", "@config.on", "@config.mode"], "effects": [["os/getenv", "GATED_VAR", {}]] },
                    { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["os/getenv", "OPEN_VAR", {}]] }
                ] }
        })).expect("trait parses");
        let knob_uses = orbital_core_base::schema::config_use::KnobUses::of(&trait_def);
        let guarded = knob_uses.guarded_transitions();
        assert_eq!(guarded, vec![0]);
        let knobs = knob_uses.guard_knobs(&guarded);
        assert_eq!(knobs, vec!["mode".to_string(), "on".to_string()]);
        let uses = config_gated_uses(&trait_def, &guarded, &knobs).expect("reads");
        assert_eq!(uses.len(), 1, "{uses:?}");
        assert!(uses[0].knobs == knobs, "{uses:?}");
    }

    fn vendor_trait(name: &str, events: &[&str], transitions: serde_json::Value, listens: serde_json::Value) -> serde_json::Value {
        let events: Vec<_> = events.iter().map(|e| json!({ "key": e })).collect();
        json!({
            "name": name, "linkedEntity": "MailRow",
            "listens": listens,
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions }
        })
    }

    fn mail_findings(grants: serde_json::Value, sendgrid_guard: Option<serde_json::Value>, listen_guard: Option<serde_json::Value>) -> Vec<OsGrantFinding> {
        let mut sendgrid_emit = json!({ "from": "idle", "to": "idle", "event": "EMAIL_SEND", "effects": [["emit", "SENDGRID_SEND", {}]] });
        if let Some(guard) = sendgrid_guard {
            sendgrid_emit["guard"] = guard;
        }
        let resend_emit = json!({ "from": "idle", "to": "idle", "event": "EMAIL_SEND", "effects": [["emit", "RESEND_SEND", {}]] });
        let mailer = vendor_trait("Mailer", &["EMAIL_SEND"], json!([sendgrid_emit, resend_emit]), json!([{ "event": "EMAIL_SEND" }]));
        let client = |name: &str, host: &str, wake: &str| {
            let mut listen = json!({ "event": wake, "triggers": "HTTP_SEND", "source": { "kind": "trait", "trait": "Mailer" } });
            if let Some(guard) = &listen_guard {
                listen["guard"] = guard.clone();
            }
            vendor_trait(
                name,
                &["INIT", "HTTP_SEND", "HC_DONE"],
                json!([
                    { "from": "idle", "to": "idle", "event": "INIT" },
                    { "from": "idle", "to": "idle", "event": "HTTP_SEND", "effects": [["os/tcp-connect", host, 443, { "emit": { "success": "HC_DONE", "failure": "HC_DONE" } }]] },
                    { "from": "idle", "to": "idle", "event": "HC_DONE" }
                ]),
                json!([listen]),
            )
        };
        let mut orbital = json!({
            "name": "Mail",
            "entity": { "name": "MailRow", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [mailer, client("SendgridHttp", "api.sendgrid.com", "SENDGRID_SEND"), client("ResendHttp", "api.resend.com", "RESEND_SEND")],
            "pages": []
        });
        orbital["osGrants"] = grants;
        let schema = program(json!(null), vec![orbital]);
        let mut all = findings(&schema, OsGrantPass::Written);
        all.extend(findings(&schema, OsGrantPass::Final));
        all
    }

    fn missing_hosts(found: &[OsGrantFinding]) -> Vec<String> {
        found.iter().filter(|f| f.code == OsGrantFindingCode::Missing).map(|f| format!("{:?} {}", f.grant, f.site)).collect()
    }

    // G-CROSS-1128: a vendor client whose only way in is an emit under a statically false guard needs no grant.
    #[test]
    fn a_client_woken_only_by_a_statically_false_emit_needs_no_grant() {
        let resend_only = json!({ "net": [{ "target": "api.resend.com:443", "kinds": ["tcp"] }] });
        let found = mail_findings(resend_only.clone(), Some(json!(["=", "resend", "sendgrid"])), None);
        assert!(missing_hosts(&found).is_empty(), "the unselected vendor's client is unreachable: {found:?}");
        let found = mail_findings(json!({}), Some(json!(["=", "resend", "sendgrid"])), None);
        let hosts = missing_hosts(&found);
        assert!(!hosts.is_empty() && hosts.iter().all(|h| h.contains("resend")), "control: the selected vendor's missing grant is reported: {found:?}");
        let found = mail_findings(resend_only.clone(), None, None);
        assert!(missing_hosts(&found).iter().any(|h| h.contains("sendgrid")), "control: both emits live keeps the requirement: {found:?}");
        let live_guard = json!(["=", "@payload.vendor", "sendgrid"]);
        let found = mail_findings(resend_only, Some(live_guard.clone()), None);
        assert!(missing_hosts(&found).iter().any(|h| h.contains("sendgrid")), "control: a guard that is not statically false keeps the requirement: {found:?}");
    }

    fn tick_client_findings(send_guard: Option<serde_json::Value>, applies_to: Option<serde_json::Value>) -> Vec<OsGrantFinding> {
        let mut emit = json!({ "from": "idle", "to": "idle", "event": "EMAIL_SEND", "effects": [["emit", "SENDGRID_SEND", {}]] });
        if let Some(guard) = send_guard {
            emit["guard"] = guard;
        }
        let mailer = vendor_trait("Mailer", &["EMAIL_SEND"], json!([emit]), json!([{ "event": "EMAIL_SEND" }]));
        let mut client = vendor_trait(
            "SendgridHttp",
            &["INIT", "HTTP_SEND", "HC_DONE"],
            json!([
                { "from": "idle", "to": "idle", "event": "INIT" },
                { "from": "idle", "to": "sent", "event": "HTTP_SEND" },
                { "from": "sent", "to": "sent", "event": "HC_DONE" }
            ]),
            json!([{ "event": "SENDGRID_SEND", "triggers": "HTTP_SEND", "source": { "kind": "trait", "trait": "Mailer" } }]),
        );
        client["stateMachine"]["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "sent" }]);
        let mut tick = json!({ "name": "retry", "interval": 1000, "effects": [["os/tcp-connect", "api.sendgrid.com", 443, { "emit": { "success": "HC_DONE", "failure": "HC_DONE" } }]] });
        if let Some(states) = applies_to {
            tick["appliesTo"] = states;
        }
        client["ticks"] = json!([tick]);
        let mut orbital = json!({
            "name": "Mail",
            "entity": { "name": "MailRow", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [mailer, client],
            "pages": []
        });
        orbital["osGrants"] = json!({});
        let schema = program(json!(null), vec![orbital]);
        let mut all = findings(&schema, OsGrantPass::Written);
        all.extend(findings(&schema, OsGrantPass::Final));
        all
    }

    // G-CROSS-1128: a tick that runs only in a state reached through an unreachable transition is itself unreachable.
    #[test]
    fn a_tick_applying_only_to_a_state_behind_an_unreachable_send_needs_no_grant() {
        let never = json!(["=", "resend", "sendgrid"]);
        let found = tick_client_findings(Some(never.clone()), Some(json!(["sent"])));
        assert!(missing_hosts(&found).is_empty(), "the retry tick's state is never entered: {found:?}");
        let found = tick_client_findings(None, Some(json!(["sent"])));
        assert!(missing_hosts(&found).iter().any(|h| h.contains("sendgrid")), "control: a live send enters the tick's state: {found:?}");
        let found = tick_client_findings(Some(never.clone()), None);
        assert!(missing_hosts(&found).iter().any(|h| h.contains("sendgrid")), "control: a tick with no appliesTo runs in the initial state: {found:?}");
        let found = tick_client_findings(Some(never), Some(json!(["idle"])));
        assert!(missing_hosts(&found).iter().any(|h| h.contains("sendgrid")), "control: a tick on the initial state runs: {found:?}");
    }

    #[test]
    fn a_listen_guard_that_is_not_statically_false_keeps_the_client_reachable() {
        let resend_only = json!({ "net": [{ "target": "api.resend.com:443", "kinds": ["tcp"] }] });
        let found = mail_findings(resend_only, None, Some(json!(["=", "@payload.host", "api.sendgrid.com"])));
        assert!(missing_hosts(&found).iter().any(|h| h.contains("sendgrid")), "control: a payload guard does not rule the client out: {found:?}");
    }

    #[test]
    fn a_knob_listed_inherit_env_uses_and_needs_those_env_grants() {
        let config = json!({"inheritEnv": {"type": "array", "default": ["HOME"]}});
        let spawn = json!([["os/spawn", "git", [], {"env": ["object/fromEntries", ["array/map", "@config.inheritEnv", ["fn", "n", ["list", "@n", null]]]]}]]);
        let found = final_of(json!({"exec": ["git"], "env": ["HOME"]}), None, spawn.clone(), config.clone());
        assert!(found.is_empty(), "the inherited HOME is used and granted: {found:?}");
        let found = final_of(json!({"exec": ["git"]}), None, spawn.clone(), config.clone());
        assert!(has(&found, OsGrantFindingCode::Missing), "an inherited variable with no env grant is missing: {found:?}");
        let found = final_of(json!({"exec": ["git"], "env": ["HOME", "OTHER"]}), None, spawn.clone(), config);
        let unused = unused_entries(&found);
        assert!(unused.len() == 1 && unused[0].contains("OTHER"), "control: an env grant the list does not name stays unused: {found:?}");
        let unresolved = final_of(json!({"exec": ["git"]}), None, spawn, json!({"inheritEnv": {"type": "array"}}));
        assert!(has(&unresolved, OsGrantFindingCode::TargetNotStatic), "a knob with no value is not static: {unresolved:?}");
    }
}

fn env_knob_program(grants: serde_json::Value, knob_type: &str) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "p", "version": "1.0.0",
        "orbitals": [{
            "name": "A", "osGrants": grants,
            "entity": { "name": "ARow", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [{
                "name": "Runner", "linkedEntity": "ARow",
                "config": { "dir": { "type": knob_type, "default": { "$env": "S3_DATA_DIR" } } },
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT" }], "transitions": [] }
            }],
            "pages": []
        }]
    }))
    .expect("schema")
}

#[test]
fn an_env_grant_a_config_env_value_reads_is_not_unused() {
    let found = findings(&env_knob_program(json!({ "env": ["S3_DATA_DIR"] }), "string"), OsGrantPass::Final);
    assert!(!found.iter().any(|f| f.code == OsGrantFindingCode::Unused), "a config value read from env uses its grant: {found:?}");
    let other = findings(&env_knob_program(json!({ "env": ["S3_DATA_DIR", "OTHER"] }), "string"), OsGrantPass::Final);
    assert_eq!(other.iter().filter(|f| f.code == OsGrantFindingCode::Unused).count(), 1, "control: a grant nothing reads is still unused: {other:?}");
}

#[test]
fn a_config_env_value_needs_an_env_grant() {
    let granted = json!({ "env": ["S3_DATA_DIR"] });
    assert!(config_env_findings(&env_knob_program(granted, "string")).is_empty());
    let ungranted = config_env_findings(&env_knob_program(json!({ "env": ["OTHER"] }), "string"));
    assert_eq!(ungranted.iter().map(|f| f.code).collect::<Vec<_>>(), vec![ConfigEnvCode::Ungranted]);
    assert_eq!((ungranted[0].knob.as_str(), ungranted[0].variable.as_str()), ("dir", "S3_DATA_DIR"));
}
