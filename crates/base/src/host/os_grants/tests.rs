use crate::json_value::from_json_value;
use super::*;
use super::requirements::{ffi_need, gpu_need, kernel_need, mem_need, need_of};
use serde_json::json;
use crate::num_width::NumWidth;

fn findings(schema: &crate::schema::OrbitalSchema, pass: OsGrantPass) -> Vec<OsGrantFinding> {
    os_grant_findings(schema, pass).expect("table")
}

fn fs_grants(glob: &str, modes: &[FsMode]) -> OsGrants {
    OsGrants {
        fs: vec![FsGrant {
            glob: glob.to_string(),
            modes: modes.to_vec(),
        }],
        ..OsGrants::default()
    }
}

fn allows(grants: &OsGrants, path: &str, mode: FsMode) -> bool {
    grants.fs_allows(Path::new(path), mode)
}

#[test]
fn empty_grants_deny_everything() {
    let g = OsGrants::default();
    assert!(g.is_empty());
    for mode in [
        FsMode::Read,
        FsMode::Write,
        FsMode::Create,
        FsMode::Remove,
        FsMode::Meta,
    ] {
        assert!(!allows(&g, "/", mode));
        assert!(!allows(&g, "/data/a", mode));
    }
    assert!(!g.exec_allows("git"));
    assert!(!g.exec_allows(""));
    for kind in [NetKind::Tcp, NetKind::Udp, NetKind::Listen] {
        assert!(!g.net_allows("localhost", 80, kind));
    }
    assert!(!g.env_allows("HOME"));
    for kind in [StdioKind::In, StdioKind::Out, StdioKind::Err] {
        assert!(!g.stdio_allows(kind));
    }
    for kind in [
        SysKind::Cpu,
        SysKind::Memory,
        SysKind::Disk,
        SysKind::Network,
        SysKind::PowerState,
        SysKind::Identity,
    ] {
        assert!(!g.sys_allows(kind));
    }
    for kind in [
        DesktopKind::Notify,
        DesktopKind::Speak,
        DesktopKind::Brightness,
        DesktopKind::Volume,
        DesktopKind::Power,
    ] {
        assert!(!g.desktop_allows(kind));
    }
}

#[test]
fn a_double_star_glob_allows_the_subtree_and_nothing_beside_it() {
    let g = fs_grants("/data/**", &[FsMode::Read]);
    assert!(allows(&g, "/data/a/b", FsMode::Read));
    assert!(allows(&g, "/data/a", FsMode::Read));
    assert!(allows(&g, "/data", FsMode::Read));
    assert!(!allows(&g, "/database", FsMode::Read));
    assert!(!allows(&g, "/database/a", FsMode::Read));
    assert!(!allows(&g, "/other/data/a", FsMode::Read));
    assert!(!allows(&g, "/", FsMode::Read));
}

#[test]
fn dot_dot_is_collapsed_and_an_escape_is_refused() {
    let g = fs_grants("/data/**", &[FsMode::Read]);
    assert!(!allows(&g, "/data/../etc/passwd", FsMode::Read));
    assert!(allows(&g, "/data/a/../b", FsMode::Read));
    assert!(allows(&g, "/etc/../data/a", FsMode::Read));
    assert!(allows(&g, "/data/./a", FsMode::Read));
    assert!(!allows(&g, "/../data/a", FsMode::Read));
    assert!(!allows(&g, "/data/../../data/a", FsMode::Read));
    let everything = fs_grants("/**", &[FsMode::Read]);
    assert!(!allows(&everything, "/..", FsMode::Read));
    assert!(allows(&everything, "/a/..", FsMode::Read));
}

#[test]
fn a_relative_path_is_denied() {
    let g = fs_grants("/**", &[FsMode::Read]);
    assert!(!allows(&g, "data/a", FsMode::Read));
    assert!(!allows(&g, "", FsMode::Read));
    assert!(!allows(&g, "./a", FsMode::Read));
}

#[test]
fn a_relative_or_dot_dot_glob_matches_nothing() {
    assert!(!allows(
        &fs_grants("data/**", &[FsMode::Read]),
        "/data/a",
        FsMode::Read
    ));
    assert!(!allows(
        &fs_grants("/data/../etc/**", &[FsMode::Read]),
        "/etc/passwd",
        FsMode::Read
    ));
    assert!(!allows(&fs_grants("", &[FsMode::Read]), "/a", FsMode::Read));
}

#[test]
fn a_mode_is_granted_only_when_listed() {
    let g = fs_grants("/data/**", &[FsMode::Read, FsMode::Write]);
    assert!(allows(&g, "/data/a", FsMode::Read));
    assert!(allows(&g, "/data/a", FsMode::Write));
    assert!(!allows(&g, "/data/a", FsMode::Create));
    assert!(!allows(&g, "/data/a", FsMode::Remove));
    assert!(!allows(&g, "/data/a", FsMode::Meta));
    assert!(!allows(
        &fs_grants("/data/**", &[]),
        "/data/a",
        FsMode::Read
    ));
}

#[test]
fn modes_of_separate_grants_do_not_mix_across_globs() {
    let g = OsGrants {
        fs: vec![
            FsGrant {
                glob: "/a/**".into(),
                modes: vec![FsMode::Read],
            },
            FsGrant {
                glob: "/b/**".into(),
                modes: vec![FsMode::Write],
            },
        ],
        ..OsGrants::default()
    };
    assert!(allows(&g, "/a/x", FsMode::Read));
    assert!(!allows(&g, "/a/x", FsMode::Write));
    assert!(allows(&g, "/b/x", FsMode::Write));
    assert!(!allows(&g, "/b/x", FsMode::Read));
}

#[test]
fn a_single_star_stays_inside_one_segment() {
    let g = fs_grants("/logs/*.log", &[FsMode::Read]);
    assert!(allows(&g, "/logs/app.log", FsMode::Read));
    assert!(allows(&g, "/logs/.log", FsMode::Read));
    assert!(!allows(&g, "/logs/app.txt", FsMode::Read));
    assert!(!allows(&g, "/logs/sub/app.log", FsMode::Read));
    assert!(!allows(&g, "/logs", FsMode::Read));
}

#[test]
fn a_question_mark_is_exactly_one_character() {
    let g = fs_grants("/t/f?.txt", &[FsMode::Read]);
    assert!(allows(&g, "/t/f1.txt", FsMode::Read));
    assert!(!allows(&g, "/t/f.txt", FsMode::Read));
    assert!(!allows(&g, "/t/f12.txt", FsMode::Read));
}

#[test]
fn a_double_star_in_the_middle_spans_any_depth_including_none() {
    let g = fs_grants("/home/**/cache", &[FsMode::Read]);
    assert!(allows(&g, "/home/cache", FsMode::Read));
    assert!(allows(&g, "/home/u/x/cache", FsMode::Read));
    assert!(!allows(&g, "/home/u/x/cache/y", FsMode::Read));
    assert!(!allows(&g, "/home/u/x", FsMode::Read));
}

#[test]
fn a_trailing_slash_and_doubled_slashes_do_not_change_the_match() {
    let g = fs_grants("/data/**", &[FsMode::Read]);
    assert!(allows(&g, "/data//a/", FsMode::Read));
    assert!(!allows(&g, "//database", FsMode::Read));
}

#[test]
fn exec_is_an_exact_string() {
    let g = OsGrants {
        exec: vec!["git".into()],
        ..OsGrants::default()
    };
    assert!(g.exec_allows("git"));
    assert!(!g.exec_allows("git "));
    assert!(!g.exec_allows("/usr/bin/git"));
    assert!(!g.exec_allows("Git"));
    assert!(!g.exec_allows("git status"));
    assert!(!g.exec_allows(""));
}

#[test]
fn net_matches_host_port_and_kind() {
    let g = OsGrants {
        net: vec![NetGrant {
            target: "db.internal:5432".into(),
            kinds: vec![NetKind::Tcp],
        }],
        ..OsGrants::default()
    };
    assert!(g.net_allows("db.internal", 5432, NetKind::Tcp));
    assert!(g.net_allows("DB.Internal", 5432, NetKind::Tcp));
    assert!(!g.net_allows("db.internal", 5433, NetKind::Tcp));
    assert!(!g.net_allows("db.internal", 5432, NetKind::Udp));
    assert!(!g.net_allows("db.internal", 5432, NetKind::Listen));
    assert!(!g.net_allows("evil.db.internal", 5432, NetKind::Tcp));
    assert!(!g.net_allows("internal", 5432, NetKind::Tcp));
}

#[test]
fn net_handles_ipv6_literals_and_ignores_malformed_entries() {
    let g = OsGrants {
        net: vec![
            NetGrant {
                target: "[::1]:8080".into(),
                kinds: vec![NetKind::Listen],
            },
            NetGrant {
                target: "no-port".into(),
                kinds: vec![NetKind::Tcp],
            },
            NetGrant {
                target: "host:notaport".into(),
                kinds: vec![NetKind::Tcp],
            },
            NetGrant {
                target: ":80".into(),
                kinds: vec![NetKind::Tcp],
            },
        ],
        ..OsGrants::default()
    };
    assert!(g.net_allows("::1", 8080, NetKind::Listen));
    assert!(g.net_allows("[::1]", 8080, NetKind::Listen));
    assert!(!g.net_allows("::1", 8080, NetKind::Tcp));
    assert!(!g.net_allows("no-port", 80, NetKind::Tcp));
    assert!(!g.net_allows("host", 80, NetKind::Tcp));
    assert!(!g.net_allows("", 80, NetKind::Tcp));
}

#[test]
fn env_is_an_exact_name() {
    let g = OsGrants {
        env: vec!["HOME".into()],
        ..OsGrants::default()
    };
    assert!(g.env_allows("HOME"));
    assert!(!g.env_allows("home"));
    assert!(!g.env_allows("HOME2"));
    assert!(!g.env_allows(""));
}

#[test]
fn stdio_sys_and_desktop_grant_only_what_is_listed() {
    let g = OsGrants {
        stdio: vec![StdioKind::Out],
        sys: vec![SysKind::Memory, SysKind::PowerState],
        desktop: vec![DesktopKind::Notify],
        ..OsGrants::default()
    };
    assert!(g.stdio_allows(StdioKind::Out));
    assert!(!g.stdio_allows(StdioKind::In));
    assert!(!g.stdio_allows(StdioKind::Err));
    assert!(g.sys_allows(SysKind::Memory));
    assert!(g.sys_allows(SysKind::PowerState));
    assert!(!g.sys_allows(SysKind::Cpu));
    assert!(!g.sys_allows(SysKind::Identity));
    assert!(g.desktop_allows(DesktopKind::Notify));
    assert!(!g.desktop_allows(DesktopKind::Power));
    assert!(!g.desktop_allows(DesktopKind::Speak));
}

#[test]
fn dev_grants_cover_a_register_window_and_an_irq_line_only() {
    let g: OsGrants = from_json_value(&json!({
        "dev": [
            {"target": "mmio:0x09000000+0x1000", "kinds": ["read", "write"]},
            {"target": "irq:33", "kinds": ["wait", "ack"]}
        ]
    }))
    .expect("dev grants");
    let mmio = |offset, width| DevResource::Mmio {
        base: 0x0900_0000,
        offset,
        width,
    };
    assert!(g.dev_allows(&mmio(0x18, 4), DevKind::Read));
    assert!(
        g.dev_allows(&mmio(0xffc, 4), DevKind::Write),
        "the last word of the window"
    );
    assert!(
        !g.dev_allows(&mmio(0xffd, 4), DevKind::Read),
        "control: one byte past the window"
    );
    assert!(
        !g.dev_allows(
            &DevResource::Mmio {
                base: 0x0900_1000,
                offset: 0,
                width: 4
            },
            DevKind::Read
        ),
        "control: another device"
    );
    assert!(g.dev_allows(&DevResource::Irq { line: 33 }, DevKind::Ack));
    assert!(
        !g.dev_allows(&DevResource::Irq { line: 34 }, DevKind::Wait),
        "control: another line"
    );
    assert!(
        !g.dev_allows(&DevResource::Irq { line: 33 }, DevKind::Read),
        "control: a register kind on an irq"
    );
    assert!(
        !OsGrants::default().dev_allows(&mmio(0, 1), DevKind::Read),
        "control: closed by default"
    );
    assert!(g.entry_problems().is_empty());
}

#[test]
fn a_dev_target_that_names_no_window_or_line_is_an_entry_problem() {
    let g = OsGrants {
        dev: vec![
            DevGrant {
                target: "mmio:0x10".into(),
                kinds: vec![DevKind::Read],
            },
            DevGrant {
                target: "irq:x".into(),
                kinds: vec![DevKind::Wait],
            },
            DevGrant {
                target: "irq:5".into(),
                kinds: vec![],
            },
            DevGrant {
                target: "mmio:0x10+0".into(),
                kinds: vec![DevKind::Read],
            },
        ],
        ..OsGrants::default()
    };
    let paths: Vec<String> = g.entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(paths, vec!["dev[0]", "dev[1]", "dev[2]", "dev[3]"]);
}

fn mem_grants(target: &str, kinds: Vec<MemKind>) -> OsGrants {
    OsGrants { mem: vec![MemGrant { target: target.into(), kinds }], ..OsGrants::default() }
}

#[test]
fn a_mem_grant_bounds_arena_capacity_and_free_needs_its_own_kind() {
    let create = |n| OsRequirement::Mem { kind: MemKind::Create, capacity: Some(n) };
    let free = OsRequirement::Mem { kind: MemKind::Free, capacity: None };
    let g = mem_grants("arena:1024", vec![MemKind::Create]);
    assert!(g.allows(&create(512)) && g.allows(&create(1024)));
    assert!(!g.allows(&create(2048)), "control: past the granted maximum");
    assert!(!g.allows(&free), "control: free is its own kind");
    assert!(!g.allows(&OsRequirement::Mem { kind: MemKind::Create, capacity: None }));
    assert!(mem_grants("arena:1024", vec![MemKind::Free]).allows(&free));
    assert!(!OsGrants::default().allows(&create(1)), "control: closed by default");
    assert!(g.entry_problems().is_empty());
    let both: OsGrants = from_json_value(&json!({"mem": [{"target": "arena:64", "kinds": ["create", "free"]}]})).expect("mem");
    assert!(both.allows(&create(64)) && both.allows(&free));
}

#[test]
fn a_malformed_mem_target_is_an_entry_problem() {
    for target in ["arena:0", "arena:", "arena:-4", "arena:0x10", "arena:99999999999999999999999", "heap:64", "arena:1k"] {
        let paths: Vec<String> = mem_grants(target, vec![MemKind::Create]).entry_problems().into_iter().map(|p| p.path).collect();
        assert_eq!(paths, vec!["mem[0]"], "{target}");
    }
    let paths: Vec<String> = mem_grants("arena:8", vec![]).entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(paths, vec!["mem[0]"], "no kind");
    assert!(mem_grants("arena:8", vec![MemKind::Free]).entry_problems().is_empty(), "control");
}

#[test]
fn mem_submit_needs_what_its_literal_commands_name() {
    let list = json!([[
        { "arena-new": { "kind": "shared", "capacity": 64 } },
        { "arena-new": { "kind": "bump", "capacity": 32 } },
        { "alloc": { "arena": { "ref": 0 }, "length": 8, "align": 8 } },
        { "atomic-add": { "block": { "ref": 1 }, "offset": 0, "delta": 1 } },
        { "arena-drop": { "arena": { "ref": 1 } } }
    ]]);
    assert_eq!(
        call(OsOp::MemSubmit, list),
        Ok(vec![
            OsRequirement::MemShared { capacity: Some(64) },
            OsRequirement::Mem { kind: MemKind::Create, capacity: Some(32) },
            OsRequirement::Mem { kind: MemKind::Atomic, capacity: None },
            OsRequirement::Mem { kind: MemKind::Free, capacity: None },
        ])
    );
    assert_eq!(
        call(OsOp::MemSubmit, json!([[{ "alloc": { "arena": { "ref": 0 }, "length": 8, "align": 8 } }]])),
        Ok(Vec::new()),
        "control: entries that make nothing need nothing"
    );
    assert_eq!(
        call(OsOp::MemSubmit, json!([[{ "arena-new": { "kind": "bump", "capacity": "@entity.size" } }]])),
        Err(0),
        "a computed capacity is not literal"
    );
    assert_eq!(
        os_possible_uses(OsOp::MemSubmit, &exprs(json!(["@entity.commands"]))).len(),
        3,
        "a computed list may use create, free and atomic"
    );
    assert!(os_possible_uses(OsOp::MemSubmit, &exprs(json!([[{ "freeze": { "block": { "ref": 0 } } }]]))).is_empty(), "control: a literal list");
}

#[test]
fn proc_submit_needs_what_its_literal_commands_name() {
    let list = json!([[
        { "create": { "kind": "row", "key": "Line#r1" } },
        { "post": { "id": "Line#r1", "message": { "event": "WORK" } } },
        { "post": { "id": "Line#r1", "message": { "event": "WORK" } } },
        { "take": { "id": "Line#r1" } }
    ]]);
    assert_eq!(
        call(OsOp::ProcSubmit, list),
        Ok(vec![
            OsRequirement::Proc { kind: ProcKind::Create },
            OsRequirement::Proc { kind: ProcKind::Post },
            OsRequirement::Proc { kind: ProcKind::Take },
        ])
    );
    assert_eq!(call(OsOp::ProcSubmit, json!([[{ "frobnicate": {} }]])), Ok(Vec::new()), "control: an unknown key needs nothing");
    assert_eq!(
        os_possible_uses(OsOp::ProcSubmit, &exprs(json!(["@entity.commands"]))).len(),
        7,
        "a computed list may use every command"
    );
    assert!(os_possible_uses(OsOp::ProcSubmit, &exprs(json!([[{ "hold": { "id": "program" } }]]))).is_empty(), "control: a literal list");
}

#[test]
fn sched_submit_needs_what_its_literal_commands_name() {
    let list = json!([[
        { "push": { "id": "Line#r1" } },
        { "push": { "id": "Line#r2" } },
        { "steal": {} }
    ]]);
    assert_eq!(
        call(OsOp::SchedSubmit, list),
        Ok(vec![OsRequirement::Sched { kind: SchedKind::Push }, OsRequirement::Sched { kind: SchedKind::Steal }])
    );
    assert_eq!(call(OsOp::SchedSubmit, json!([[{ "frobnicate": {} }]])), Ok(Vec::new()), "control: an unknown key needs nothing");
    assert_eq!(
        os_possible_uses(OsOp::SchedSubmit, &exprs(json!(["@entity.commands"]))).len(),
       6,
        "a computed list may use every command"
    );
    assert!(os_possible_uses(OsOp::SchedSubmit, &exprs(json!([[{ "park": { "id": "program" } }]]))).is_empty(), "control: a literal list");
}

#[test]
fn clock_submit_needs_what_its_literal_commands_name() {
    let list = json!([[
        { "arm": { "key": "a", "at": 1, "trait": "T", "event": "E" } },
        { "arm": { "key": "b", "at": 2, "trait": "T", "event": "E" } },
        { "cancel": { "key": "a" } },
        { "take": { "now": 3 } }
    ]]);
    assert_eq!(
        call(OsOp::ClockSubmit, list),
        Ok(vec![OsRequirement::Clock { kind: ClockKind::Arm }, OsRequirement::Clock { kind: ClockKind::Cancel }, OsRequirement::Clock { kind: ClockKind::Take }])
    );
    assert_eq!(call(OsOp::ClockSubmit, json!([[{ "frobnicate": {} }]])), Ok(Vec::new()), "control: an unknown key needs nothing");
    assert_eq!(
        os_possible_uses(OsOp::ClockSubmit, &exprs(json!(["@entity.commands"]))).len(),
        3,
        "a computed list may use every command"
    );
    assert!(os_possible_uses(OsOp::ClockSubmit, &exprs(json!([[{ "cancel": { "key": "a" } }]]))).is_empty(), "control: a literal list");
}

fn exprs(args: serde_json::Value) -> Vec<SExpression> {
    from_json_value(&args).expect("args")
}

#[test]
fn a_shared_mem_grant_bounds_shared_arenas_and_admits_atomics() {
    let shared = |n| OsRequirement::MemShared { capacity: Some(n) };
    let create = |n| OsRequirement::Mem { kind: MemKind::Create, capacity: Some(n) };
    let atomic = OsRequirement::Mem { kind: MemKind::Atomic, capacity: None };
    let g = mem_grants("shared:1024", vec![MemKind::Create, MemKind::Atomic]);
    assert!(g.allows(&shared(1024)) && g.allows(&shared(8)) && g.allows(&atomic));
    assert!(!g.allows(&shared(2048)), "control: past the granted maximum");
    assert!(!g.allows(&create(8)), "control: a shared target does not admit a plain arena");
    let arena = mem_grants("arena:1024", vec![MemKind::Create, MemKind::Free]);
    assert!(!arena.allows(&shared(8)), "control: an arena target does not admit a shared arena");
    assert!(!arena.allows(&atomic), "control: atomics need a shared target");
    assert!(!mem_grants("shared:1024", vec![MemKind::Create]).allows(&atomic), "control: atomic is its own kind");
    assert!(!mem_grants("shared:1024", vec![MemKind::Atomic]).allows(&shared(8)), "control: create is its own kind");
    assert!(mem_grants("shared:8", vec![MemKind::Free]).allows(&OsRequirement::Mem { kind: MemKind::Free, capacity: None }));
    assert!(g.entry_problems().is_empty());
    assert_eq!(mem_target("shared:64"), Some(MemTarget::Shared { max_bytes: 64 }));
    for target in ["shared:0", "shared:", "shared:1k", "shared:-1"] {
        let paths: Vec<String> = mem_grants(target, vec![MemKind::Create]).entry_problems().into_iter().map(|p| p.path).collect();
        assert_eq!(paths, vec!["mem[0]"], "{target}");
    }
    let paths: Vec<String> = mem_grants("arena:64", vec![MemKind::Atomic]).entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(paths, vec!["mem[0]"], "atomic on an arena target");
}

#[test]
fn arena_new_of_kind_shared_needs_a_shared_target() {
    let never = |_: &SExpression| false;
    let need = |args: serde_json::Value| mem_need(&exprs(args), MemKind::Create, (Some(1), Some(0)), &never);
    assert_eq!(need(json!(["shared", 256])), Ok(vec![OsRequirement::MemShared { capacity: Some(256) }]));
    assert_eq!(need(json!(["bump", 256])), Ok(vec![OsRequirement::Mem { kind: MemKind::Create, capacity: Some(256) }]), "control");
    assert_eq!(need(json!(["@entity.kind", 256])), Err(0), "a computed kind is not literal");
    assert_eq!(need(json!(["shared", "@entity.size"])), Err(1), "a computed capacity is not literal");
    let grant: OsGrantNeed = from_json_value(&json!({"kind": "mem", "access": "create", "capacity": 1, "arenaKind": 0})).expect("need");
    assert_eq!(grant, OsGrantNeed::Mem { access: MemKind::Create, capacity: Some(1), arena_kind: Some(0), commands: None });
    let atomic = mem_need(&exprs(json!(["@x", 0])), MemKind::Atomic, (None, None), &never);
    assert_eq!(atomic, Ok(vec![OsRequirement::Mem { kind: MemKind::Atomic, capacity: None }]));
}

fn gpu_grants(target: &str, kinds: Vec<GpuKind>) -> OsGrants {
    OsGrants { gpu: vec![GpuGrant { target: target.into(), kinds }], ..OsGrants::default() }
}

#[test]
fn a_gpu_target_parses_a_positive_decimal_device_bound() {
    assert_eq!(gpu_target("device:1024"), Some(GpuTarget { max_bytes: 1024 }));
    for target in ["device:0", "device:", "device:-1", "device:0x10", "device:1k", "device:99999999999999999999999", "gpu:64", "arena:64"] {
        assert_eq!(gpu_target(target), None, "{target}");
    }
}

#[test]
fn a_gpu_grant_allows_only_the_kinds_it_lists() {
    let need = |kind| OsRequirement::Gpu { kind };
    let g = gpu_grants("device:4096", vec![GpuKind::Open, GpuKind::Compute]);
    assert!(g.allows(&need(GpuKind::Open)) && g.allows(&need(GpuKind::Compute)));
    assert!(!g.allows(&need(GpuKind::Render)) && !g.allows(&need(GpuKind::Readback)), "control: each kind is its own");
    assert!(!OsGrants::default().allows(&need(GpuKind::Open)), "control: closed by default");
    let both: OsGrants = from_json_value(&json!({"gpu": [{"target": "device:64", "kinds": ["render", "readback"]}]})).expect("gpu");
    assert!(both.allows(&need(GpuKind::Render)) && both.allows(&need(GpuKind::Readback)) && !both.allows(&need(GpuKind::Open)));
    assert!(g.entry_problems().is_empty());
}

#[test]
fn gpu_needs_come_from_the_literal_command_list() {
    let compute = || OsRequirement::Gpu { kind: GpuKind::Compute };
    let render = || OsRequirement::Gpu { kind: GpuKind::Render };
    let commands = |list: serde_json::Value| gpu_need(&exprs(json!(["@device", list])), GpuKind::Compute, Some(1));
    assert_eq!(
        commands(json!([{"compute": {"pipeline": "@p"}}, {"render": {"pipeline": "@q"}}, {"copy": {}}, {"compute": {}}])),
        vec![compute(), render()]
    );
    assert_eq!(commands(json!([{"copy": {}}, {"clear": {}}, {"timestamp": {}}, {"write": {}}])), Vec::new(), "other commands need nothing");
    assert_eq!(
        commands(json!([{"write": {}}, {"compute": {}}, {"read": {}}, {"read": {}}])),
        vec![compute(), OsRequirement::Gpu { kind: GpuKind::Readback }],
        "a read needs readback, once"
    );
    assert_eq!(commands(json!([])), Vec::new());
    assert_eq!(commands(json!([{"compute": {}, "render": {}}])), Vec::new(), "an entry with two keys is not a command");
    assert_eq!(commands(json!("@entity.commands")), Vec::new(), "control: a non-literal list gives no requirement");
    assert_eq!(gpu_need(&exprs(json!(["@device"])), GpuKind::Open, None), vec![OsRequirement::Gpu { kind: GpuKind::Open }]);
    let grant: OsGrantNeed = from_json_value(&json!({"kind": "gpu", "access": "open", "commands": 1})).expect("need");
    assert_eq!(grant, OsGrantNeed::Gpu { access: GpuKind::Open, commands: Some(1) });
    let bare: OsGrantNeed = from_json_value(&json!({"kind": "gpu", "access": "readback"})).expect("need");
    assert_eq!(bare, OsGrantNeed::Gpu { access: GpuKind::Readback, commands: None });
    let deferred = |_: &SExpression| false;
    assert_eq!(need_of(&grant, &exprs(json!(["@d", [{"render": {}}]])), &deferred), Ok(vec![render()]));
}

#[test]
fn a_malformed_gpu_grant_is_an_entry_problem() {
    for target in ["device:0", "device:", "device:1k", "arena:8", "device"] {
        let paths: Vec<String> = gpu_grants(target, vec![GpuKind::Open]).entry_problems().into_iter().map(|p| p.path).collect();
        assert_eq!(paths, vec!["gpu[0]"], "{target}");
    }
    let paths: Vec<String> = gpu_grants("device:8", vec![]).entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(paths, vec!["gpu[0]"], "no kind");
    let twice = OsGrants {
        gpu: vec![
            GpuGrant { target: "device:8".into(), kinds: vec![GpuKind::Open] },
            GpuGrant { target: "device:8".into(), kinds: vec![GpuKind::Compute] },
        ],
        ..OsGrants::default()
    };
    let paths: Vec<String> = twice.entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(paths, vec!["gpu[1]"], "the same target twice");
}

#[test]
fn gpu_atoms_union_and_covers() {
    let a = gpu_grants("device:64", vec![GpuKind::Open, GpuKind::Compute]);
    let atoms: Vec<String> = a.atoms().into_iter().map(|atom| atom.label).collect();
    assert_eq!(atoms, vec!["gpu \"device:64\" open".to_string(), "gpu \"device:64\" compute".to_string()]);
    let mut merged = gpu_grants("device:64", vec![GpuKind::Open]);
    merged.union(&gpu_grants("device:64", vec![GpuKind::Render, GpuKind::Open]));
    merged.union(&gpu_grants("device:8", vec![GpuKind::Readback]));
    assert_eq!(merged.gpu.len(), 2);
    assert_eq!(merged.gpu[0].kinds, vec![GpuKind::Open, GpuKind::Render]);
    assert_eq!(covers(&a, &gpu_grants("device:32", vec![GpuKind::Compute])), Ok(()));
    assert_eq!(
        covers(&a, &gpu_grants("device:128", vec![GpuKind::Compute, GpuKind::Render])),
        Err(vec!["gpu \"device:128\" [compute]".to_string(), "gpu \"device:128\" [render]".to_string()]),
        "a larger device is not covered"
    );
}

fn kernel_grants(entries: &[(&str, &[KernelKind])]) -> OsGrants {
    OsGrants {
        kernel: entries.iter().map(|(target, kinds)| KernelGrant { target: (*target).into(), kinds: kinds.to_vec() }).collect(),
        ..OsGrants::default()
    }
}

fn apply(name: &str) -> OsRequirement {
    OsRequirement::Kernel { kind: KernelKind::Call, operator: Some(name.to_string()) }
}

#[test]
fn an_apply_grant_covers_an_exact_name_or_a_namespace() {
    let ns = kernel_grants(&[("apply:math/*", &[KernelKind::Call])]);
    assert!(ns.allows(&apply("math/add")) && ns.allows(&apply("math/sqrt")));
    assert!(!ns.allows(&apply("str/concat")), "control: another namespace");
    assert!(!ns.allows(&apply("mathx/add")), "control: a longer namespace name");
    assert!(!ns.allows(&apply("math/")), "control: no operator after the slash");
    assert!(!ns.allows(&OsRequirement::Kernel { kind: KernelKind::Call, operator: None }), "control: no name");
    let symbol = kernel_grants(&[("apply:+", &[KernelKind::Call])]);
    assert!(symbol.kernel_allows(KernelKind::Call, Some("+")), "a bare symbol operator is an exact name");
    assert!(!symbol.kernel_allows(KernelKind::Call, Some("-")), "control: only that operator");
    let exact = kernel_grants(&[("apply:str/concat", &[KernelKind::Call])]);
    assert!(exact.allows(&apply("str/concat")));
    assert!(!exact.allows(&apply("str/concat-all")) && !exact.allows(&apply("str/split")), "control: exact only");
    assert!(!OsGrants::default().allows(&apply("math/add")), "control: closed by default");
    assert!(ns.entry_problems().is_empty() && exact.entry_problems().is_empty());
}

#[test]
fn queue_introspect_and_guest_grants_each_admit_their_own_kind() {
    let all = kernel_grants(&[
        ("queue", &[KernelKind::Reorder]),
        ("introspect", &[KernelKind::Read]),
        ("guest", &[KernelKind::Spawn]),
    ]);
    for kind in [KernelKind::Reorder, KernelKind::Read, KernelKind::Spawn] {
        assert!(all.allows(&OsRequirement::Kernel { kind, operator: None }), "{kind:?}");
        let one = kernel_grants(&[(
            match kind {
                KernelKind::Reorder => "queue",
                KernelKind::Read => "introspect",
                _ => "guest",
            },
            &[kind],
        )]);
        for other in [KernelKind::Reorder, KernelKind::Read, KernelKind::Spawn] {
            assert_eq!(one.allows(&OsRequirement::Kernel { kind: other, operator: None }), other == kind, "{kind:?} vs {other:?}");
        }
    }
    assert!(!all.allows(&apply("math/add")), "control: no apply grant");
    assert!(all.entry_problems().is_empty());
    let g: OsGrants = from_json_value(&json!({"kernel": [{"target": "queue", "kinds": ["reorder"]}]})).expect("kernel");
    assert!(g.allows(&OsRequirement::Kernel { kind: KernelKind::Reorder, operator: None }));
}

#[test]
fn a_malformed_kernel_target_or_kind_is_an_entry_problem() {
    for target in ["apply:", "apply:*", "apply:/*", "apply:math/**", "apply:ma*th/add", "apply: math/add", "apply:math/", "apply:/add", "queues", "guest:x", "apply"] {
        let paths: Vec<String> = kernel_grants(&[(target, &[KernelKind::Call])]).entry_problems().into_iter().map(|p| p.path).collect();
        assert_eq!(paths, vec!["kernel[0]"], "{target}");
    }
    let wrong = kernel_grants(&[("queue", &[KernelKind::Call])]).entry_problems();
    assert_eq!(wrong.len(), 1, "a kind the target does not grant");
    assert_eq!(kernel_grants(&[("queue", &[])]).entry_problems().len(), 1, "no kind");
    assert!(kernel_grants(&[("queue", &[KernelKind::Reorder])]).entry_problems().is_empty(), "control");
}

#[test]
fn kernel_calls_need_the_operator_they_name() {
    let never = |_: &SExpression| false;
    let need = |args: serde_json::Value| kernel_need(&exprs(args), KernelKind::Call, Some(0), &never);
    assert_eq!(need(json!(["math/add", []])), Ok(vec![apply("math/add")]));
    assert_eq!(need(json!(["@entity.op", []])), Err(0), "control: a computed operator is not literal");
    assert_eq!(
        kernel_need(&exprs(json!(["ready"])), KernelKind::Reorder, None, &never),
        Ok(vec![OsRequirement::Kernel { kind: KernelKind::Reorder, operator: None }])
    );
}

#[test]
fn kernel_atoms_and_union_merge_kinds_per_target() {
    let a = kernel_grants(&[("queue", &[KernelKind::Reorder]), ("apply:math/*", &[KernelKind::Call])]);
    let atoms = a.atoms();
    assert_eq!(atoms.iter().filter(|x| x.path.starts_with("kernel[")).count(), 2);
    let mut merged = kernel_grants(&[("queue", &[KernelKind::Reorder])]);
    merged.union(&a);
    assert_eq!(merged.kernel.len(), 2);
    assert_eq!(merged.kernel[0].kinds, vec![KernelKind::Reorder], "control: no duplicate kind");
    assert!(!merged.is_empty() && OsGrants::default().is_empty());
}

fn ffi_grants(entries: &[(&str, &str, &str)]) -> OsGrants {
    OsGrants {
        ffi: entries
            .iter()
            .map(|(library, symbol, signature)| FfiGrant { library: (*library).into(), symbol: (*symbol).into(), signature: (*signature).into() })
            .collect(),
        ..OsGrants::default()
    }
}

#[test]
fn the_ffi_signature_grammar_is_closed() {
    assert_eq!(
        parse_ffi_signature("(f64) -> f64"),
        Ok(FfiSignature { params: vec![FfiType::Num(NumWidth::F64)], ret: FfiRet::Scalar(FfiType::Num(NumWidth::F64)) })
    );
    assert_eq!(
        parse_ffi_signature("(mutptr, u64) -> void"),
        Ok(FfiSignature { params: vec![FfiType::MutPtr, FfiType::Num(NumWidth::U64)], ret: FfiRet::Void })
    );
    assert_eq!(parse_ffi_signature("() -> i32"), Ok(FfiSignature { params: vec![], ret: FfiRet::Scalar(FfiType::Num(NumWidth::I32)) }));
    assert_eq!(
        parse_ffi_signature("  ( ptr ,i8,u16 )->u8 "),
        Ok(FfiSignature { params: vec![FfiType::Ptr, FfiType::Num(NumWidth::I8), FfiType::Num(NumWidth::U16)], ret: FfiRet::Scalar(FfiType::Num(NumWidth::U8)) }),
        "whitespace around commas and the arrow is tolerated"
    );
    let eight = parse_ffi_signature("(i8, i8, i8, i8, i8, i8, i8, i8) -> void").expect("eight is the limit");
    assert_eq!(eight.params.len(), FFI_MAX_PARAMS);
    for refused in [
        "(f64) -> ptr",
        "(f64) -> mutptr",
        "(i8, i8, i8, i8, i8, i8, i8, i8, i8) -> void",
        "(f65) -> void",
        "(f64,) -> void",
        "(, f64) -> void",
        "(f64)",
        "(f64) -> ",
        "(f64) -> float",
        "f64 -> f64",
        "(f64 -> f64",
    ] {
        assert!(parse_ffi_signature(refused).is_err(), "{refused}");
    }
    assert!(parse_ffi_signature("(f65) -> void").expect_err("unknown").contains("f65"), "the error names the type");
    assert!(parse_ffi_signature("(f64) -> ptr").expect_err("ptr").contains("ptr"));
}

#[test]
fn ffi_allows_the_exact_library_and_symbol_and_returns_the_granted_signature() {
    let g = ffi_grants(&[("/lib/libm.so", "cos", "(f64) -> f64"), ("/lib/libm.so", "bzero", "(mutptr, u64) -> void")]);
    let need = |library: &str, symbol: &str| OsRequirement::Ffi { library: library.into(), symbol: symbol.into() };
    assert!(g.allows(&need("/lib/libm.so", "cos")));
    assert!(g.allows(&need("/lib/libm.so", "bzero")));
    assert!(!g.allows(&need("/lib/libm.so", "sin")), "control: another symbol");
    assert!(!g.allows(&need("/lib/libc.so", "cos")), "control: another library");
    assert!(!g.allows(&need("/lib/libm.so.6", "cos")), "control: the library is not prefix-matched");
    assert!(!OsGrants::default().allows(&need("/lib/libm.so", "cos")), "control: closed by default");
    assert_eq!(
        g.ffi_signature("/lib/libm.so", "bzero"),
        Some(FfiSignature { params: vec![FfiType::MutPtr, FfiType::Num(NumWidth::U64)], ret: FfiRet::Void })
    );
    assert_eq!(g.ffi_signature("/lib/libm.so", "sin"), None, "control: not granted");
    assert_eq!(ffi_grants(&[("l", "f", "nonsense")]).ffi_signature("l", "f"), None);
}

#[test]
fn ffi_calls_need_the_library_and_symbol_they_name() {
    let never = |_: &SExpression| false;
    let need = |args: serde_json::Value| ffi_need(&exprs(args), 0, 1, &never);
    assert_eq!(
        need(json!(["/lib/libm.so", "cos", []])),
        Ok(vec![OsRequirement::Ffi { library: "/lib/libm.so".into(), symbol: "cos".into() }])
    );
    assert_eq!(need(json!(["@entity.lib", "cos"])), Err(0), "a computed library is not static");
    assert_eq!(need(json!(["/lib/libm.so", "@entity.sym"])), Err(1), "a computed symbol is not static");
    let deferred = |expr: &SExpression| matches!(expr, SExpression::String(s) if s == "@config.lib");
    assert_eq!(ffi_need(&exprs(json!(["@config.lib", "cos"])), 0, 1, &deferred), Ok(Vec::new()), "a deferred library contributes nothing");
    assert_eq!(requirement_target_positions(OsOp::FfiCall), vec![0, 1]);
}

#[test]
fn a_malformed_ffi_entry_is_an_entry_problem() {
    let bad = ffi_grants(&[("/lib/libm.so", "cos", "(f64) -> ptr")]).entry_problems();
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].path, "ffi[0]");
    assert!(bad[0].message.contains("cos") && bad[0].message.contains("ptr"), "{}", bad[0].message);
    let dup = ffi_grants(&[("l", "f", "(f64) -> f64"), ("l", "f", "(i32) -> i32")]).entry_problems();
    assert_eq!(dup.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), vec!["ffi[1]"], "the second is the duplicate");
    assert_eq!(ffi_grants(&[("", "f", "() -> void")]).entry_problems().len(), 1, "empty library");
    assert!(ffi_grants(&[("l", "f", "() -> void"), ("m", "f", "() -> void")]).entry_problems().is_empty(), "control: one symbol in two libraries");
    assert!(ffi_grants(&[("l", "f", "(f64) -> f64")]).entry_problems().is_empty(), "control");
}

#[test]
fn ffi_atoms_union_and_covers() {
    let a = ffi_grants(&[("l", "f", "(f64) -> f64"), ("l", "g", "() -> void")]);
    assert_eq!(a.atoms().iter().filter(|x| x.path.starts_with("ffi[")).count(), 2);
    let mut merged = ffi_grants(&[("l", "f", "(f64) -> f64")]);
    merged.union(&a);
    assert_eq!(merged.ffi.len(), 2, "control: no duplicate entry");
    assert!(!merged.is_empty());
    assert_eq!(covers(&a, &ffi_grants(&[("l", "g", "() -> void")])), Ok(()));
    assert_eq!(covers(&a, &ffi_grants(&[("l", "h", "() -> void")])), Err(vec!["ffi \"l\" h".to_string()]));
    assert!(covers(&a, &ffi_grants(&[("l", "f", "(i32) -> i32")])).is_err(), "a different signature is not the held grant");
    let parsed: OsGrants = from_json_value(&json!({"ffi": [{"library": "l", "symbol": "f", "signature": "() -> void"}]})).expect("ffi");
    assert_eq!(parsed.ffi.len(), 1);
}

#[test]
fn device_calls_need_their_window_or_line() {
    let call = |op, args: serde_json::Value| {
        os_requirements(
            op,
            &from_json_value::<Vec<SExpression>>(&args).expect("args"),
        )
    };
    let mmio = |offset, width, kind| OsRequirement::Dev {
        resource: DevResource::Mmio {
            base: 0x0900_0000,
            offset,
            width,
        },
        kind,
    };
    assert_eq!(
        call(OsOp::MmioRead, json!([150994944, 24, 4])),
        Ok(vec![mmio(24, 4, DevKind::Read)])
    );
    assert_eq!(
        call(OsOp::MmioWrite, json!([150994944, 0, 1, 65])),
        Ok(vec![mmio(0, 1, DevKind::Write)])
    );
    assert_eq!(
        call(OsOp::IrqWait, json!([33])),
        Ok(vec![OsRequirement::Dev {
            resource: DevResource::Irq { line: 33 },
            kind: DevKind::Wait
        }])
    );
    assert_eq!(
        call(OsOp::IrqAck, json!([33])),
        Ok(vec![OsRequirement::Dev {
            resource: DevResource::Irq { line: 33 },
            kind: DevKind::Ack
        }])
    );
    assert_eq!(
        call(OsOp::MmioRead, json!([150994944, "@entity.offset", 4])),
        Err(1),
        "control: a computed offset is not literal"
    );
    let deferred =
        |arg: &SExpression| matches!(arg, SExpression::String(s) if s.starts_with("@config."));
    let args: Vec<SExpression> =
        from_json_value(&json!(["@config.base", 24, 4])).expect("args");
    assert_eq!(
        os_requirements_deferring(OsOp::MmioRead, &args, &deferred),
        Ok(vec![]),
        "a config base is checked by the host"
    );
}

#[test]
fn grants_deserialize_from_the_documented_spellings() {
    let g: OsGrants = from_json_value(&json!({
        "fs": [{"glob": "/data/**", "modes": ["read", "create"]}],
        "exec": ["git"],
        "net": [{"target": "db.internal:5432", "kinds": ["tcp", "listen"]}],
        "env": ["HOME"],
        "stdio": ["out", "err"],
        "sys": ["power-state"],
        "desktop": ["notify", "power"]
    }))
    .expect("grants");
    assert!(allows(&g, "/data/x", FsMode::Create));
    assert!(g.net_allows("db.internal", 5432, NetKind::Listen));
    assert!(g.sys_allows(SysKind::PowerState));
    assert!(g.desktop_allows(DesktopKind::Power));
    assert!(!g.is_empty());
    let empty: OsGrants = from_json_value(&json!({})).expect("empty");
    assert!(empty.is_empty());
    assert!(from_json_value::<OsGrants>(&json!({"sys": ["gpu"]})).is_err());
}

fn call(op: OsOp, args: serde_json::Value) -> Result<Vec<OsRequirement>, usize> {
    let args: Vec<SExpression> = from_json_value(&args).expect("args");
    os_requirements(op, &args)
}

fn fs_req(path: &str, mode: FsMode) -> OsRequirement {
    OsRequirement::Fs {
        path: path.to_string(),
        mode,
    }
}

#[test]
fn a_target_picked_from_a_literal_list_needs_every_element_it_can_pick() {
    let env = |name: &str| OsRequirement::Env {
        name: name.to_string(),
    };
    assert_eq!(
        call(
            OsOp::Getenv,
            json!([["array/nth", ["list", "PATH", "HOME"], "@entity.cursor"]])
        ),
        Ok(vec![env("PATH"), env("HOME")])
    );
    assert_eq!(
        call(
            OsOp::Spawn,
            json!([["array/nth", ["list", "gh", "git"], "@entity.i"], []])
        ),
        Ok(vec![
            OsRequirement::Exec {
                command: "gh".into()
            },
            OsRequirement::Exec {
                command: "git".into()
            }
        ])
    );
    assert_eq!(
        call(
            OsOp::ReadFile,
            json!([["nth", ["list", "/data/a", "/data/b"], "@entity.i"]])
        ),
        Ok(vec![
            fs_req("/data/a", FsMode::Read),
            fs_req("/data/b", FsMode::Read)
        ])
    );
}

#[test]
fn a_command_picked_from_a_config_fed_mixed_list_needs_each_anchored_or_plain_command() {
    let picked = call(
        OsOp::Spawn,
        json!([["array/nth", [{ "anchor": { "env": "ORB_BUN_PATH" } }, { "anchor": "exe-dir", "path": "bun" }, "bun"], "@entity.cmdCursor"], []]),
    );
    assert_eq!(
        picked,
        Ok(vec![
            OsRequirement::ExecAnchored {
                anchor: GrantAnchor::Env("ORB_BUN_PATH".into()),
                path: None
            },
            OsRequirement::ExecAnchored {
                anchor: GrantAnchor::ExeDir,
                path: Some("bun".into())
            },
            OsRequirement::Exec {
                command: "bun".into()
            },
        ])
    );
    assert_eq!(
        call(
            OsOp::Spawn,
            json!([["array/nth", [{ "anchor": "exe-dir", "path": "@entity.p" }, "bun"], "@entity.i"], []])
        ),
        Err(0),
        "control: a computed anchored path in the list is still not static"
    );
    assert_eq!(
        call(
            OsOp::Spawn,
            json!([["array/nth", ["let", [["knob_cmds", ["list", { "anchor": "exe-dir", "path": "bun" }, "bun"], "<declared type>"]], "@knob_cmds"], "@entity.cmdCursor"], []])
        ),
        Ok(vec![
            OsRequirement::ExecAnchored {
                anchor: GrantAnchor::ExeDir,
                path: Some("bun".into())
            },
            OsRequirement::Exec {
                command: "bun".into()
            },
        ]),
        "a knob's literal bound by its declaring let is the same list"
    );
    assert_eq!(
        call(
            OsOp::Spawn,
            json!([
                [
                    "array/nth",
                    [
                        "let",
                        [["knob_cmds", ["list", "bun"], "<declared type>"]],
                        "@other"
                    ],
                    "@entity.cmdCursor"
                ],
                []
            ])
        ),
        Err(0),
        "control: a let that does not read its binding back is not a static list"
    );
}

#[test]
fn a_literal_index_into_a_literal_list_needs_only_that_element() {
    assert_eq!(
        call(
            OsOp::Getenv,
            json!([["array/nth", ["list", "PATH", "HOME"], 1]])
        ),
        Ok(vec![OsRequirement::Env {
            name: "HOME".into()
        }])
    );
    assert_eq!(
        call(OsOp::Getenv, json!([["array/nth", ["list", "PATH"], 3]])),
        Ok(vec![])
    );
}

#[test]
fn control_a_pick_from_a_computed_list_or_a_computed_element_is_still_not_static() {
    assert_eq!(
        call(OsOp::Getenv, json!([["array/nth", "@entity.names", 0]])),
        Err(0)
    );
    assert_eq!(
        call(
            OsOp::Getenv,
            json!([["array/nth", ["list", "PATH", "@entity.other"], "@entity.i"]])
        ),
        Err(0)
    );
    assert_eq!(
        call(OsOp::Getenv, json!([["str/concat", "A", "@entity.x"]])),
        Err(0)
    );
}

#[test]
fn a_file_call_needs_its_literal_path_in_the_mode_the_host_checks() {
    assert_eq!(
        call(OsOp::ReadFile, json!(["/data/a"])),
        Ok(vec![fs_req("/data/a", FsMode::Read)])
    );
    assert_eq!(
        call(OsOp::WriteFile, json!(["/data/a", "x"])),
        Ok(vec![fs_req("/data/a", FsMode::Write)])
    );
    assert_eq!(
        call(OsOp::Rename, json!(["/a/x", "/b/y"])),
        Ok(vec![
            fs_req("/a/x", FsMode::Remove),
            fs_req("/b/y", FsMode::Create)
        ])
    );
    assert_eq!(
        call(OsOp::Chmod, json!(["/a", 420])),
        Ok(vec![fs_req("/a", FsMode::Meta)])
    );
}

#[test]
fn a_computed_target_names_the_argument_that_is_not_a_literal() {
    assert_eq!(call(OsOp::ReadFile, json!(["@payload.path"])), Err(0));
    assert_eq!(
        call(OsOp::ReadFile, json!([["path-join", "/a", "b"]])),
        Err(0)
    );
    assert_eq!(call(OsOp::Copy, json!(["/a", "@payload.to"])), Err(1));
    assert_eq!(
        call(OsOp::TcpConnect, json!(["db.internal", "@payload.port"])),
        Err(1)
    );
    assert_eq!(call(OsOp::Open, json!(["/a", "@payload.flags"])), Err(1));
}

#[test]
fn open_reads_its_modes_from_the_flags() {
    assert_eq!(
        call(OsOp::Open, json!(["/a", "r"])),
        Ok(vec![fs_req("/a", FsMode::Read)])
    );
    assert_eq!(
        call(OsOp::Open, json!(["/a", "w"])),
        Ok(vec![fs_req("/a", FsMode::Write)])
    );
    assert_eq!(
        call(OsOp::Open, json!(["/a", "w+x"])),
        Ok(vec![
            fs_req("/a", FsMode::Write),
            fs_req("/a", FsMode::Read),
            fs_req("/a", FsMode::Create)
        ])
    );
}

#[test]
fn spawn_needs_the_command_its_cwd_and_each_inherited_stream() {
    let needs = call(
        OsOp::Spawn,
        json!(["git", ["status"], {"cwd": "/repo", "stdout": "inherit", "stderr": "pipe"}]),
    )
    .expect("literal");
    assert_eq!(
        needs,
        vec![
            OsRequirement::Exec {
                command: "git".into()
            },
            fs_req("/repo", FsMode::Read),
            OsRequirement::Stdio {
                kind: StdioKind::Out
            }
        ]
    );
    assert_eq!(call(OsOp::Spawn, json!(["@payload.cmd", []])), Err(0));
    assert_eq!(
        call(OsOp::Spawn, json!(["git", [], {"cwd": "@payload.dir"}])),
        Err(2)
    );
    assert_eq!(
        call(
            OsOp::Spawn,
            json!(["git", [], {"cwd": null, "stdin": "null"}])
        ),
        Ok(vec![OsRequirement::Exec {
            command: "git".into()
        }])
    );
}

#[test]
fn a_spawn_env_entry_that_inherits_the_host_value_needs_that_env_grant() {
    assert_eq!(
        call(
            OsOp::Spawn,
            json!(["git", [], {"env": {"PATH": null, "FOO": "bar", "HOME": null}}])
        ),
        Ok(vec![
            OsRequirement::Exec {
                command: "git".into()
            },
            OsRequirement::Env {
                name: "PATH".into()
            },
            OsRequirement::Env {
                name: "HOME".into()
            },
        ])
    );
    assert_eq!(
        call(OsOp::Spawn, json!(["git", [], {"env": {"FOO": "bar"}}])),
        Ok(vec![OsRequirement::Exec {
            command: "git".into()
        }]),
        "control: a literal value inherits nothing"
    );
}

#[test]
fn a_glob_needs_read_on_its_literal_prefix() {
    assert_eq!(
        call(OsOp::Glob, json!(["/data/**/*.log"])),
        Ok(vec![fs_req("/data", FsMode::Read)])
    );
    assert_eq!(
        call(OsOp::Glob, json!(["/*.log"])),
        Ok(vec![fs_req("/", FsMode::Read)])
    );
}

#[test]
fn sys_desktop_and_net_calls_map_to_their_kind_and_handle_calls_need_nothing() {
    assert_eq!(
        call(OsOp::MemoryInfo, json!([])),
        Ok(vec![OsRequirement::Sys {
            kind: SysKind::Memory
        }])
    );
    assert_eq!(
        call(OsOp::Notify, json!(["t", "b"])),
        Ok(vec![OsRequirement::Desktop {
            kind: DesktopKind::Notify
        }])
    );
    assert_eq!(
        call(OsOp::TcpConnect, json!(["db.internal", 5432])),
        Ok(vec![OsRequirement::Net {
            host: "db.internal".into(),
            port: 5432,
            kinds: vec![NetKind::Tcp]
        }])
    );
    assert_eq!(call(OsOp::Close, json!(["@payload.fd"])), Ok(vec![]));
    assert_eq!(call(OsOp::Pid, json!([])), Ok(vec![]));
    assert_eq!(
        call(OsOp::CurrentExe, json!([])),
        Ok(vec![]),
        "like os/cwd and os/pid, a fact of the process itself"
    );
    assert_eq!(
        call(OsOp::Hostname, json!([])),
        Ok(vec![OsRequirement::Sys {
            kind: SysKind::Identity
        }]),
        "control: a host fact needs sys"
    );
}

#[test]
fn a_requirement_is_the_tagged_wire_shape_and_round_trips() {
    let cases = [
        (
            OsRequirement::Fs {
                path: "/a".into(),
                mode: FsMode::Read,
            },
            json!({"need":"fs","path":"/a","mode":"read"}),
        ),
        (
            OsRequirement::Exec {
                command: "git".into(),
            },
            json!({"need":"exec","command":"git"}),
        ),
        (
            OsRequirement::Net {
                host: "h".into(),
                port: 80,
                kinds: vec![NetKind::Tcp],
            },
            json!({"need":"net","host":"h","port":80,"kinds":["tcp"]}),
        ),
        (
            OsRequirement::Env { name: "FOO".into() },
            json!({"need":"env","name":"FOO"}),
        ),
        (
            OsRequirement::Stdio {
                kind: StdioKind::Out,
            },
            json!({"need":"stdio","kind":"out"}),
        ),
        (
            OsRequirement::Sys {
                kind: SysKind::PowerState,
            },
            json!({"need":"sys","kind":"power-state"}),
        ),
        (
            OsRequirement::Desktop {
                kind: DesktopKind::Notify,
            },
            json!({"need":"desktop","kind":"notify"}),
        ),
    ];
    for (need, wire) in cases {
        assert_eq!(serde_json::to_value(&need).unwrap(), wire);
        assert_eq!(from_json_value::<OsRequirement>(&wire).unwrap(), need);
    }
    assert!(from_json_value::<OsRequirement>(&json!({"need":"fs","path":"/a"})).is_err());
    assert!(from_json_value::<OsRequirement>(&json!({"need":"nope"})).is_err());
}

#[test]
fn allows_is_the_one_dispatch_over_the_family_matchers() {
    let g = OsGrants {
        fs: vec![FsGrant {
            glob: "/data/**".into(),
            modes: vec![FsMode::Read],
        }],
        exec: vec!["git".into()],
        net: vec![NetGrant {
            target: "db.internal:5432".into(),
            kinds: vec![NetKind::Tcp],
        }],
        sys: vec![SysKind::Memory],
        ..OsGrants::default()
    };
    assert!(g.allows(&fs_req("/data/a", FsMode::Read)));
    assert!(!g.allows(&fs_req("/data/a", FsMode::Write)));
    assert!(g.allows(&OsRequirement::Exec {
        command: "git".into()
    }));
    assert!(!g.allows(&OsRequirement::Exec {
        command: "rm".into()
    }));
    assert!(g.allows(&OsRequirement::Net {
        host: "db.internal".into(),
        port: 5432,
        kinds: vec![NetKind::Udp, NetKind::Tcp]
    }));
    assert!(!g.allows(&OsRequirement::Net {
        host: "db.internal".into(),
        port: 5432,
        kinds: vec![NetKind::Udp]
    }));
    assert!(g.allows(&OsRequirement::Sys {
        kind: SysKind::Memory
    }));
    assert!(!g.allows(&OsRequirement::Desktop {
        kind: DesktopKind::Notify
    }));
}

#[test]
fn an_orbital_holds_the_app_level_plus_its_own_and_the_program_the_union() {
    let schema: crate::schema::OrbitalSchema = from_json_value(&json!({
        "name": "p", "version": "1.0.0",
        "osGrants": {"stdio": ["out"]},
        "orbitals": [
            {"name": "A", "entity": {"name": "E", "fields": []}, "traits": [], "pages": [],
             "osGrants": {"exec": ["git"]}},
            {"name": "B", "entity": {"name": "F", "fields": []}, "traits": [], "pages": []}
        ]
    }))
    .expect("schema");
    let a = schema.orbital_os_grants(&schema.orbitals[0]);
    assert!(a.exec_allows("git") && a.stdio_allows(StdioKind::Out));
    let b = schema.orbital_os_grants(&schema.orbitals[1]);
    assert!(!b.exec_allows("git") && b.stdio_allows(StdioKind::Out));
    let program = schema.program_os_grants();
    assert!(program.exec_allows("git") && program.stdio_allows(StdioKind::Out));
    assert!(schema.os_grants_of([&schema.orbitals[1]]).exec.is_empty());
}

#[test]
fn an_egress_origin_grants_no_raw_socket() {
    let schema: crate::schema::OrbitalSchema = from_json_value(&json!({
        "name": "p", "version": "1.0.0", "egress": ["https://api.example.com"],
        "orbitals": [{"name": "A", "entity": {"name": "E", "fields": []}, "traits": [], "pages": []}]
    }))
    .expect("schema");
    assert!(schema.program_os_grants().is_empty());
    assert!(schema.orbital_os_grants(&schema.orbitals[0]).is_empty());
}

#[test]
fn every_kind_name_matches_its_serde_spelling() {
    fn spelling<T: Serialize>(kind: &T) -> String {
        serde_json::to_value(kind)
            .expect("ser")
            .as_str()
            .expect("str")
            .to_string()
    }
    for k in FsMode::ALL {
        assert_eq!(k.name(), spelling(k));
    }
    for k in NetKind::ALL {
        assert_eq!(k.name(), spelling(k));
    }
    for k in StdioKind::ALL {
        assert_eq!(k.name(), spelling(k));
    }
    for k in SysKind::ALL {
        assert_eq!(k.name(), spelling(k));
    }
    for k in DesktopKind::ALL {
        assert_eq!(k.name(), spelling(k));
    }
    assert_eq!(
        (
            FsMode::ALL.len(),
            NetKind::ALL.len(),
            StdioKind::ALL.len(),
            SysKind::ALL.len(),
            DesktopKind::ALL.len()
        ),
        (5, 3, 3, 9, 5)
    );
}

#[test]
fn atoms_split_one_mode_or_kind_each_and_each_allows_only_itself() {
    let g = OsGrants {
        fs: vec![FsGrant {
            glob: "/d/**".into(),
            modes: vec![FsMode::Read, FsMode::Write],
        }],
        net: vec![NetGrant {
            target: "h:1".into(),
            kinds: vec![NetKind::Tcp],
        }],
        exec: vec!["git".into()],
        ..OsGrants::default()
    };
    let atoms = g.atoms();
    assert_eq!(atoms.len(), 4);
    assert_eq!(atoms[0].path, "fs[0]");
    assert!(atoms[0].grants.fs_allows(Path::new("/d/x"), FsMode::Read));
    assert!(!atoms[0].grants.fs_allows(Path::new("/d/x"), FsMode::Write));
    assert!(atoms[1].grants.fs_allows(Path::new("/d/x"), FsMode::Write));
    assert_eq!(atoms[2].path, "exec[0]");
    assert_eq!(atoms[3].path, "net[0]");
    assert!(OsGrants::default().atoms().is_empty());
}

#[test]
fn entry_problems_name_every_shape_that_cannot_match() {
    let bad = OsGrants {
        fs: vec![
            FsGrant {
                glob: "data/**".into(),
                modes: vec![FsMode::Read],
            },
            FsGrant {
                glob: "/a/../b".into(),
                modes: vec![FsMode::Read],
            },
            FsGrant {
                glob: "/ok/**".into(),
                modes: vec![],
            },
        ],
        exec: vec!["git status".into(), "".into()],
        net: vec![
            NetGrant {
                target: "no-port".into(),
                kinds: vec![NetKind::Tcp],
            },
            NetGrant {
                target: "h:1".into(),
                kinds: vec![],
            },
        ],
        env: vec!["A=B".into(), "".into()],
        ..OsGrants::default()
    };
    let paths: Vec<String> = bad.entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(
        paths,
        ["fs[0]", "fs[1]", "fs[2]", "exec[0]", "exec[1]", "net[0]", "net[1]", "env[0]", "env[1]"]
    );
    let good = OsGrants {
        fs: vec![FsGrant {
            glob: "/d/**".into(),
            modes: vec![FsMode::Read],
        }],
        exec: vec!["git".into()],
        net: vec![NetGrant {
            target: "[::1]:80".into(),
            kinds: vec![NetKind::Listen],
        }],
        env: vec!["HOME".into()],
        ..OsGrants::default()
    };
    assert!(good.entry_problems().is_empty());
}

fn grant(glob: &str, modes: &[FsMode]) -> OsGrants {
    OsGrants {
        fs: vec![FsGrant {
            glob: glob.into(),
            modes: modes.to_vec(),
        }],
        ..OsGrants::default()
    }
}

#[test]
fn an_anchored_grant_matches_paths_written_under_the_same_anchor_only() {
    let home = grant("~/.orb/**", &[FsMode::Read]);
    assert!(home.fs_allows(Path::new("~/.orb/package.json"), FsMode::Read));
    assert!(
        !home.fs_allows(Path::new("~/.orb/package.json"), FsMode::Write),
        "control: the mode still counts"
    );
    assert!(
        !home.fs_allows(Path::new("./.orb/package.json"), FsMode::Read),
        "control: another anchor is another place"
    );
    assert!(
        !home.fs_allows(Path::new("/.orb/package.json"), FsMode::Read),
        "control: an absolute path is not under the home anchor"
    );
    assert!(
        !home.fs_allows(Path::new("~/.orb/../.ssh/id"), FsMode::Read),
        "edge: climbing out of the anchored tree is refused"
    );
    assert!(
        !home.fs_allows(Path::new("~/../etc/passwd"), FsMode::Read),
        "edge: climbing above the anchor is refused"
    );
    let start = grant("./**", &[FsMode::Read]);
    assert!(start.fs_tree_allows(Path::new("./"), FsMode::Read));
    assert!(start.fs_allows(Path::new("./docs/a.md"), FsMode::Read));
    assert!(
        start.atoms().len() == 1 && start.entry_problems().is_empty(),
        "an anchored glob is a valid entry"
    );
}

#[test]
fn a_host_checks_an_absolute_path_against_anchored_grants_through_its_anchors() {
    let anchors = OsAnchors {
        home: Some(PathBuf::from("/home/u")),
        start: Some(PathBuf::from("/work/p")),
        ..OsAnchors::default()
    };
    let grants = OsGrants {
        fs: vec![
            FsGrant {
                glob: "~/.orb/**".into(),
                modes: vec![FsMode::Write],
            },
            FsGrant {
                glob: "./**".into(),
                modes: vec![FsMode::Read],
            },
        ],
        ..OsGrants::default()
    };
    assert!(grants.fs_allows_at(Path::new("/home/u/.orb/x.json"), FsMode::Write, &anchors));
    assert!(grants.fs_allows_at(Path::new("/work/p/src/a.ts"), FsMode::Read, &anchors));
    assert!(grants.fs_tree_allows_at(Path::new("/work/p/"), FsMode::Read, &anchors));
    assert!(
        !grants.fs_allows_at(Path::new("/home/u/.ssh/id"), FsMode::Write, &anchors),
        "control: outside the anchored tree"
    );
    assert!(
        !grants.fs_allows_at(Path::new("/work/other/a"), FsMode::Read, &anchors),
        "control: a sibling of the start directory"
    );
    let unknown = OsAnchors::default();
    assert!(
        !grants.fs_allows_at(Path::new("/home/u/.orb/x.json"), FsMode::Write, &unknown),
        "edge: an anchor the host does not know grants nothing"
    );
    assert_eq!(
        anchors.expand("~/.orb/x").unwrap(),
        Some(PathBuf::from("/home/u/.orb/x"))
    );
    assert_eq!(
        anchors.expand("./a").unwrap(),
        Some(PathBuf::from("/work/p/a"))
    );
    assert_eq!(
        anchors.expand("/abs").unwrap(),
        None,
        "control: an absolute path is not anchored"
    );
    assert_eq!(
        anchors.expand("rel").unwrap(),
        None,
        "control: a bare relative path keeps the working-directory rule"
    );
    assert!(
        unknown.expand("~/x").is_err(),
        "edge: an anchor the host cannot place is an error"
    );
}

fn boot(exe_dir: Option<&str>, env: &[(&str, &str)]) -> OsAnchors {
    OsAnchors {
        exe_dir: exe_dir.map(PathBuf::from),
        env: EnvSnapshot::from_pairs(env.iter().map(|(k, v)| (k.to_string(), v.to_string()))),
        ..OsAnchors::default()
    }
}

fn anchored(fs: Vec<AnchoredFsGrant>, exec: Vec<AnchoredExec>) -> OsGrants {
    OsGrants {
        anchored: AnchoredGrants {
            fs,
            exec,
            net: Vec::new(),
        },
        ..OsGrants::default()
    }
}

fn afs(anchor: GrantAnchor, glob: &str) -> AnchoredFsGrant {
    AnchoredFsGrant {
        anchor,
        glob: glob.into(),
        modes: vec![FsMode::Read],
    }
}

fn aexec(anchor: GrantAnchor, path: Option<&str>) -> AnchoredExec {
    AnchoredExec {
        anchor,
        path: path.map(str::to_string),
    }
}

#[test]
fn an_anchored_grant_matches_nothing_until_a_host_resolves_it() {
    let g = anchored(
        vec![afs(GrantAnchor::ExeDir, "agent/**")],
        vec![aexec(GrantAnchor::ExeDir, Some("bun"))],
    );
    assert!(!g.is_empty());
    assert!(!g.fs_allows(Path::new("/opt/orb/agent/cli.js"), FsMode::Read));
    assert!(
        !g.fs_allows(Path::new("/agent/cli.js"), FsMode::Read),
        "control: the relative glob is not read as absolute"
    );
    assert!(!g.exec_allows("bun") && !g.exec_allows("/opt/orb/bun"));
    let (resolved, problems) = g.resolve_anchors(&boot(Some("/opt/orb"), &[]));
    assert!(problems.is_empty(), "{problems:?}");
    assert!(
        resolved.anchored.is_empty(),
        "resolution empties the anchored part"
    );
    assert!(resolved.fs_allows(Path::new("/opt/orb/agent/cli.js"), FsMode::Read));
    assert!(resolved.fs_allows(Path::new("/opt/orb/agent"), FsMode::Read));
    assert!(
        !resolved.fs_allows(Path::new("/opt/orb/agent/cli.js"), FsMode::Write),
        "control: the mode still counts"
    );
    assert!(
        !resolved.fs_allows(Path::new("/opt/orb/other"), FsMode::Read),
        "control: a sibling of the anchored tree"
    );
    assert!(
        !resolved.fs_allows(Path::new("/opt/orb/agent/../../etc/passwd"), FsMode::Read),
        "edge: climbing out is refused"
    );
    assert!(resolved.exec_allows("/opt/orb/bun"));
    assert!(
        !resolved.exec_allows("bun"),
        "control: the anchored command is the resolved path, not the bare name"
    );
}

#[test]
fn an_env_anchor_roots_at_its_boot_value_and_names_the_command_itself_without_a_path() {
    let g = anchored(
        vec![afs(GrantAnchor::Env("ORB_AGENT_DIR".into()), "**")],
        vec![aexec(GrantAnchor::Env("ORB_BUN_PATH".into()), None)],
    );
    let host = boot(
        None,
        &[
            ("ORB_AGENT_DIR", "/srv/agent/"),
            ("ORB_BUN_PATH", "/usr/local/bin/bun"),
        ],
    );
    let (resolved, problems) = g.resolve_anchors(&host);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(
        resolved.fs[0].glob, "/srv/agent/**",
        "a trailing slash in the value is normalized"
    );
    assert!(resolved.fs_allows(Path::new("/srv/agent/cli.js"), FsMode::Read));
    assert!(
        !resolved.fs_allows(Path::new("/srv/agentx/cli.js"), FsMode::Read),
        "control: a prefix-sharing sibling"
    );
    assert_eq!(resolved.exec, ["/usr/local/bin/bun"]);
    let under = anchored(
        Vec::new(),
        vec![aexec(GrantAnchor::Env("ORB_HOME".into()), Some("bin/bun"))],
    );
    let (resolved, _) = under.resolve_anchors(&boot(None, &[("ORB_HOME", "/o")]));
    assert_eq!(resolved.exec, ["/o/bin/bun"]);
}

#[test]
fn an_unset_relative_or_widening_anchor_grants_nothing_and_is_reported() {
    let env = |name: &str| GrantAnchor::Env(name.into());
    let g = anchored(
        vec![
            afs(env("UNSET"), "**"),
            afs(env("EMPTY"), "**"),
            afs(env("REL"), "**"),
            afs(env("WILD"), "**"),
        ],
        vec![
            aexec(env("UNSET"), None),
            aexec(GrantAnchor::ExeDir, Some("bun")),
        ],
    );
    let host = boot(None, &[("EMPTY", ""), ("REL", "agent"), ("WILD", "/a/*")]);
    let (resolved, problems) = g.resolve_anchors(&host);
    assert!(
        resolved.fs.is_empty() && resolved.exec.is_empty(),
        "nothing is widened: {resolved:?}"
    );
    assert!(!resolved.fs_allows(Path::new("/x"), FsMode::Read));
    let paths: Vec<&str> = problems.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "anchored.fs[0]",
            "anchored.fs[1]",
            "anchored.fs[2]",
            "anchored.fs[3]",
            "anchored.exec[0]",
            "anchored.exec[1]"
        ]
    );
    assert!(
        problems[0].message.contains("unset"),
        "{}",
        problems[0].message
    );
    assert!(
        problems[2].message.contains("not an absolute path"),
        "{}",
        problems[2].message
    );
    assert!(
        problems[3].message.contains("glob character"),
        "{}",
        problems[3].message
    );
    assert!(
        problems[5].message.contains("executable"),
        "edge: a host that cannot place exe-dir: {}",
        problems[5].message
    );
    let plain = OsGrants {
        exec: vec!["/opt/bin/bun".into(), "bun".into()],
        ..g.clone()
    };
    let (kept, found) = plain.resolve_anchors(&host);
    assert_eq!(
        kept.exec,
        ["/opt/bin/bun"],
        "control: an absolute entry passes through unresolved anchors untouched, a bare name not found on the boot PATH grants nothing"
    );
    assert!(found.iter().any(|p| p.path == "exec[1]" && p.message.contains("\"bun\"")), "{found:?}");
}

#[test]
fn an_unset_env_anchor_is_silent_when_the_program_declares_a_home_entry_with_the_same_modes() {
    let env = |name: &str| GrantAnchor::Env(name.into());
    let rw = vec![FsMode::Read, FsMode::Write];
    let mut g = anchored(
        vec![AnchoredFsGrant {
            anchor: env("STORE_DIR"),
            glob: "**".into(),
            modes: rw.clone(),
        }],
        Vec::new(),
    );
    g.fs = vec![FsGrant {
        glob: "~/store/**".into(),
        modes: vec![FsMode::Read, FsMode::Write, FsMode::Remove],
    }];
    let (resolved, problems) = g.resolve_anchors(&boot(None, &[]));
    assert!(
        problems.is_empty(),
        "the declared home entry is the anchor choice: {problems:?}"
    );
    assert!(
        resolved.anchored.fs.is_empty(),
        "the unset anchor still grants nothing"
    );

    let (set, problems) = g.resolve_anchors(&boot(None, &[("STORE_DIR", "/custom")]));
    assert!(
        problems.is_empty() && set.fs.iter().any(|f| f.glob == "/custom/**"),
        "control: a set variable resolves as before: {set:?}"
    );

    let (_, relative) = g.resolve_anchors(&boot(None, &[("STORE_DIR", "rel")]));
    assert_eq!(
        relative.len(),
        1,
        "edge: a set but unusable value is still reported: {relative:?}"
    );

    g.fs = vec![FsGrant {
        glob: "~/store/**".into(),
        modes: vec![FsMode::Read],
    }];
    let (_, narrow) = g.resolve_anchors(&boot(None, &[]));
    assert_eq!(
        narrow.len(),
        1,
        "edge: a home entry with fewer modes is no stand-in: {narrow:?}"
    );

    g.fs = vec![FsGrant {
        glob: "/data/**".into(),
        modes: rw,
    }];
    let (_, other) = g.resolve_anchors(&boot(None, &[]));
    assert_eq!(
        other.len(),
        1,
        "edge: only a home entry is the declared anchor: {other:?}"
    );

    let (_, none) = anchored(
        vec![AnchoredFsGrant {
            anchor: env("STORE_DIR"),
            glob: "**".into(),
            modes: vec![FsMode::Read],
        }],
        Vec::new(),
    )
    .resolve_anchors(&boot(None, &[]));
    assert_eq!(
        none.len(),
        1,
        "control: with no other declaration the unset anchor is reported"
    );
}

#[test]
fn a_variable_set_after_boot_never_moves_an_env_anchor() {
    let host = boot(None, &[]);
    std::env::set_var("ORB_GRANT_ANCHOR_TEST_LATE", "/late");
    let g = anchored(
        vec![afs(
            GrantAnchor::Env("ORB_GRANT_ANCHOR_TEST_LATE".into()),
            "**",
        )],
        Vec::new(),
    );
    let (resolved, problems) = g.resolve_anchors(&host);
    std::env::remove_var("ORB_GRANT_ANCHOR_TEST_LATE");
    assert!(resolved.fs.is_empty() && problems.len() == 1);
    assert!(
        !format!("{:?}", boot(None, &[("SECRET", "hunter2")])).contains("hunter2"),
        "the snapshot's Debug names variables only"
    );
}

#[test]
fn anchored_entries_round_trip_split_into_atoms_and_report_bad_shapes() {
    let g = anchored(
        vec![AnchoredFsGrant {
            anchor: GrantAnchor::ExeDir,
            glob: "agent/**".into(),
            modes: vec![FsMode::Read, FsMode::Meta],
        }],
        vec![
            aexec(GrantAnchor::Env("ORB_BUN_PATH".into()), None),
            aexec(GrantAnchor::ExeDir, Some("bun")),
        ],
    );
    let wire = serde_json::to_value(&g).unwrap();
    assert_eq!(
        wire["anchored"],
        json!({"fs": [{"anchor": "exe-dir", "glob": "agent/**", "modes": ["read", "meta"]}],
               "exec": [{"anchor": {"env": "ORB_BUN_PATH"}}, {"anchor": "exe-dir", "path": "bun"}]})
    );
    assert_eq!(from_json_value::<OsGrants>(&wire).unwrap(), g);
    assert!(
        serde_json::to_value(OsGrants::default())
            .unwrap()
            .get("anchored")
            .is_none(),
        "control: no anchored key when empty"
    );
    let labels: Vec<String> = g.atoms().into_iter().map(|a| a.label).collect();
    assert_eq!(
        labels,
        [
            r#"fs exe-dir "agent/**" read"#,
            r#"fs exe-dir "agent/**" meta"#,
            "exec env ORB_BUN_PATH",
            r#"exec exe-dir "bun""#
        ]
    );
    assert!(g.entry_problems().is_empty());
    let mut merged = OsGrants::default();
    merged.union(&g);
    merged.union(&g);
    assert_eq!(merged, g, "union is idempotent over anchored entries");
    let bad = anchored(
        vec![
            afs(GrantAnchor::ExeDir, "/abs/**"),
            afs(GrantAnchor::ExeDir, "../up/**"),
            afs(GrantAnchor::ExeDir, "~/x"),
            AnchoredFsGrant {
                anchor: GrantAnchor::ExeDir,
                glob: "a".into(),
                modes: vec![],
            },
            afs(GrantAnchor::Env("A=B".into()), "**"),
        ],
        vec![
            aexec(GrantAnchor::ExeDir, None),
            aexec(GrantAnchor::ExeDir, Some("../bun")),
            aexec(GrantAnchor::ExeDir, Some("b*")),
        ],
    );
    let paths: Vec<String> = bad.entry_problems().into_iter().map(|p| p.path).collect();
    assert_eq!(
        paths,
        [
            "anchored.fs[0]",
            "anchored.fs[1]",
            "anchored.fs[2]",
            "anchored.fs[3]",
            "anchored.fs[4]",
            "anchored.exec[0]",
            "anchored.exec[1]",
            "anchored.exec[2]"
        ]
    );
}

#[test]
fn an_anchored_path_argument_needs_an_anchored_grant_on_the_same_anchor() {
    let cwd_docs = anchored(vec![afs(GrantAnchor::Cwd, "docs/**")], Vec::new());
    let read = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": "docs/Almadar_Gaps.md"}]),
    )
    .expect("static");
    assert_eq!(
        read,
        vec![OsRequirement::FsAnchored {
            anchor: GrantAnchor::Cwd,
            path: "docs/Almadar_Gaps.md".into(),
            mode: FsMode::Read
        }]
    );
    assert!(cwd_docs.allows(&read[0]));
    let outside = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": "src/a.rs"}]),
    )
    .unwrap();
    assert!(
        !cwd_docs.allows(&outside[0]),
        "control: outside the anchored glob"
    );
    let escape = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": "docs/../../etc/passwd"}]),
    )
    .unwrap();
    assert!(
        !cwd_docs.allows(&escape[0]),
        "edge: climbing above the anchor"
    );
    let other = call(
        OsOp::ReadFile,
        json!([{"anchor": "exe-dir", "path": "docs/a.md"}]),
    )
    .unwrap();
    assert!(
        !cwd_docs.allows(&other[0]),
        "control: another anchor is another place"
    );
    assert!(
        !cwd_docs.allows(&fs_req("docs/a.md", FsMode::Read)),
        "control: a plain path is never covered by an anchored grant"
    );
    let write = call(
        OsOp::WriteFile,
        json!([{"anchor": "cwd", "path": "docs/a.md"}, "x"]),
    )
    .unwrap();
    assert!(
        !cwd_docs.allows(&write[0]),
        "control: the mode still counts"
    );
    let env = anchored(
        vec![afs(GrantAnchor::Env("ORB_AGENT_DIR".into()), "**")],
        Vec::new(),
    );
    let entry = call(
        OsOp::Exists,
        json!([{"anchor": {"env": "ORB_AGENT_DIR"}, "path": "cli.js"}]),
    )
    .unwrap();
    assert!(env.allows(&entry[0]));
    let itself = call(OsOp::Exists, json!([{"anchor": {"env": "ORB_AGENT_DIR"}}])).unwrap();
    assert!(
        env.allows(&itself[0]),
        "a `**` glob covers the anchor itself"
    );
    assert!(
        !env.allows(
            &call(
                OsOp::Exists,
                json!([{"anchor": {"env": "OTHER"}, "path": "cli.js"}])
            )
            .unwrap()[0]
        ),
        "control: another variable"
    );
}

#[test]
fn a_computed_anchored_path_needs_the_tree_under_its_literal_directory() {
    let tree = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": ["str/concat", "docs/", "@entity.name"]}]),
    )
    .unwrap();
    assert_eq!(
        tree,
        vec![OsRequirement::FsAnchoredTree {
            anchor: GrantAnchor::Cwd,
            root: "docs/".into(),
            mode: FsMode::Read
        }]
    );
    assert!(anchored(vec![afs(GrantAnchor::Cwd, "docs/**")], Vec::new()).allows(&tree[0]));
    assert!(
        !anchored(vec![afs(GrantAnchor::Cwd, "src/*.md")], Vec::new()).allows(&tree[0]),
        "control: a glob that cannot reach under the directory"
    );
    let whole = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": "@entity.path"}]),
    )
    .unwrap();
    assert_eq!(
        whole,
        vec![OsRequirement::FsAnchoredTree {
            anchor: GrantAnchor::Cwd,
            root: String::new(),
            mode: FsMode::Read
        }]
    );
    assert!(anchored(vec![afs(GrantAnchor::Cwd, "**")], Vec::new()).allows(&whole[0]));
    assert!(
        anchored(vec![afs(GrantAnchor::Cwd, "docs/**")], Vec::new()).allows(&whole[0]),
        "a narrow glob covers it; the host checks the resolved path"
    );
    assert!(
        !anchored(vec![afs(GrantAnchor::ExeDir, "docs/**")], Vec::new()).allows(&whole[0]),
        "control: another anchor"
    );
    assert_eq!(
        call(
            OsOp::ReadFile,
            json!([{"anchor": "@entity.where", "path": "a"}])
        ),
        Err(0),
        "the anchor itself must be a literal"
    );
    assert_eq!(
        call(
            OsOp::ReadFile,
            json!([{"anchor": {"env": "@entity.n"}, "path": "a"}])
        ),
        Err(0)
    );
    assert_eq!(
        call(
            OsOp::ReadFile,
            json!([{"anchor": "cwd", "path": "a", "extra": 1}])
        ),
        Err(0),
        "control: an object of another shape is not an anchored path"
    );
}

#[test]
fn an_anchored_glob_needs_read_on_the_tree_its_literal_prefix_reaches() {
    let tree = |root: &str| {
        vec![OsRequirement::FsAnchoredTree {
            anchor: GrantAnchor::Cwd,
            root: root.into(),
            mode: FsMode::Read,
        }]
    };
    assert_eq!(
        call(
            OsOp::Glob,
            json!([{"anchor": "cwd", "path": "docs/**/*.md"}])
        ),
        Ok(tree("docs/"))
    );
    assert_eq!(
        call(
            OsOp::Glob,
            json!([{"anchor": "cwd", "path": "*/package.json"}])
        ),
        Ok(tree(""))
    );
    assert_eq!(
        call(OsOp::Glob, json!([{"anchor": "cwd", "path": "docs/a.md"}])),
        Ok(tree("docs/")),
        "edge: no wildcard reaches its directory"
    );
    let computed = call(
        OsOp::Glob,
        json!([{"anchor": "cwd", "path": "@entity.pattern"}]),
    )
    .unwrap();
    assert_eq!(computed, tree(""));
    assert_eq!(
        call(
            OsOp::Glob,
            json!([{"anchor": "cwd", "path": ["str/concat", "src/", "@entity.p"]}])
        ),
        Ok(tree("src/"))
    );
    let manifests = anchored(vec![afs(GrantAnchor::Cwd, "**/package.json")], Vec::new());
    assert!(
        manifests.allows(&computed[0]),
        "a narrow anchored glob covers it; the host checks every result"
    );
    assert!(
        !anchored(
            vec![afs(GrantAnchor::ExeDir, "**/package.json")],
            Vec::new()
        )
        .allows(&computed[0]),
        "control: another anchor"
    );
    let escape = call(OsOp::Glob, json!([{"anchor": "cwd", "path": "../**"}])).unwrap();
    assert!(
        !anchored(vec![afs(GrantAnchor::Cwd, "**")], Vec::new()).allows(&escape[0]),
        "edge: a glob climbing above the anchor is never covered"
    );
    assert_eq!(
        call(OsOp::Glob, json!(["@entity.pattern"])),
        Err(0),
        "control: an unanchored computed glob stays a static error"
    );
    assert_eq!(
        call(
            OsOp::Glob,
            json!([{"anchor": "@entity.where", "path": "*"}])
        ),
        Err(0),
        "the anchor itself must be a literal"
    );
}

#[test]
fn a_computed_anchored_path_is_covered_by_a_narrow_glob_that_can_reach_under_its_directory() {
    let lolo = |modes: Vec<FsMode>| {
        anchored(
            vec![AnchoredFsGrant {
                anchor: GrantAnchor::Cwd,
                glob: "**/*.lolo".into(),
                modes,
            }],
            Vec::new(),
        )
    };
    let read = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": "@payload.path"}]),
    )
    .unwrap();
    let write = call(
        OsOp::WriteFile,
        json!([{"anchor": "cwd", "path": "@payload.path"}, "x"]),
    )
    .unwrap();
    let rw = lolo(vec![FsMode::Read, FsMode::Write]);
    assert!(
        rw.allows(&read[0]) && rw.allows(&write[0]),
        "the host enforces the glob on the resolved path"
    );
    assert!(
        !lolo(vec![FsMode::Read]).allows(&write[0]),
        "control: the mode still counts"
    );
    assert!(
        !anchored(
            vec![AnchoredFsGrant {
                anchor: GrantAnchor::ExeDir,
                glob: "**/*.lolo".into(),
                modes: vec![FsMode::Read]
            }],
            Vec::new()
        )
        .allows(&read[0]),
        "control: another anchor"
    );
    let under = call(
        OsOp::ReadFile,
        json!([{"anchor": "cwd", "path": ["str/concat", "src/", "@payload.name"]}]),
    )
    .unwrap();
    assert!(anchored(vec![afs(GrantAnchor::Cwd, "src/*.lolo")], Vec::new()).allows(&under[0]));
    assert!(
        rw.allows(&under[0]),
        "a leading `**` reaches under any directory"
    );
    assert!(
        !anchored(vec![afs(GrantAnchor::Cwd, "docs/*.lolo")], Vec::new()).allows(&under[0]),
        "control: a sibling directory"
    );
    assert!(
        !anchored(vec![afs(GrantAnchor::Cwd, "src")], Vec::new()).allows(&under[0]),
        "edge: a glob naming the directory itself reaches nothing under it"
    );
    assert!(
        !anchored(Vec::new(), Vec::new()).allows(&read[0]),
        "control: no anchored glob at all"
    );
}

#[test]
fn spawn_takes_an_anchored_command_and_cwd() {
    let needs = call(
        OsOp::Spawn,
        json!([{"anchor": "exe-dir", "path": "bun"}, [], {"cwd": {"anchor": "cwd"}}]),
    )
    .unwrap();
    assert_eq!(
        needs,
        vec![
            OsRequirement::ExecAnchored {
                anchor: GrantAnchor::ExeDir,
                path: Some("bun".into())
            },
            OsRequirement::FsAnchored {
                anchor: GrantAnchor::Cwd,
                path: String::new(),
                mode: FsMode::Read
            },
        ]
    );
    let g = anchored(
        Vec::new(),
        vec![
            aexec(GrantAnchor::ExeDir, Some("bun")),
            aexec(GrantAnchor::Env("ORB_BUN_PATH".into()), None),
        ],
    );
    assert!(g.allows(&needs[0]));
    assert!(g.allows(&OsRequirement::ExecAnchored {
        anchor: GrantAnchor::Env("ORB_BUN_PATH".into()),
        path: None
    }));
    assert!(
        !g.allows(&OsRequirement::ExecAnchored {
            anchor: GrantAnchor::ExeDir,
            path: Some("node".into())
        }),
        "control: another command"
    );
    assert!(
        !g.allows(&OsRequirement::Exec {
            command: "bun".into()
        }),
        "control: the bare name is not granted"
    );
    assert_eq!(
        call(
            OsOp::Spawn,
            json!([{"anchor": "exe-dir", "path": "@entity.cmd"}, []])
        ),
        Err(0),
        "a command is never computed"
    );
    assert_eq!(anchored_arg_positions(OsOp::Spawn), [0]);
    assert_eq!(anchored_arg_positions(OsOp::Rename), [0, 1]);
    assert!(anchored_arg_positions(OsOp::Getenv).is_empty());
}

#[test]
fn every_os_operation_reads_its_needs_from_the_operator_table_at_arguments_that_exist() {
    let mut handle_calls = Vec::new();
    for op in OsOp::ALL {
        let needs = os_grant_needs(*op);
        if needs.is_empty() {
            handle_calls.push(op.name());
        }
        for need in needs {
            let positions: Vec<usize> = match need {
                OsGrantNeed::Fs { path, .. } => vec![*path],
                OsGrantNeed::FsGlob { glob } => vec![*glob],
                OsGrantNeed::FsOpen { path, flags } => vec![*path, *flags],
                OsGrantNeed::Exec { command, options } => vec![*command, *options],
                OsGrantNeed::Env { name } => vec![*name],
                OsGrantNeed::Net { host, port, .. } => {
                    std::iter::once(*host).chain(*port).collect()
                }
                OsGrantNeed::Kv { store, .. } => vec![*store],
                OsGrantNeed::Mmio {
                    base,
                    offset,
                    width,
                    ..
                } => vec![*base, *offset, *width],
                OsGrantNeed::Irq { line, .. } => vec![*line],
                OsGrantNeed::Mem { capacity, arena_kind, .. } => capacity.iter().chain(arena_kind).copied().collect(),
                OsGrantNeed::Kernel { operator, .. } => operator.iter().copied().collect(),
                OsGrantNeed::SelfSignal { pid } => vec![*pid],
                OsGrantNeed::Ffi { library, symbol } => vec![*library, *symbol],
                OsGrantNeed::Gpu { commands, .. } => commands.iter().copied().collect(),
                OsGrantNeed::Stdio { .. }
                | OsGrantNeed::Sys { .. }
                | OsGrantNeed::Proc { .. }
                | OsGrantNeed::Sched { .. }
                | OsGrantNeed::Clock { .. }
                | OsGrantNeed::Desktop { .. } => Vec::new(),
            };
            for at in positions {
                assert!(
                    at < op.max_args().expect("table"),
                    "{} names argument {at}, past its {} arguments",
                    op.name(),
                    op.max_args().expect("table")
                );
            }
        }
    }
    handle_calls.sort_unstable();
    let mut expected = vec![
        "os/close",
        "os/read",
        "os/write",
        "os/seek",
        "os/fsync",
        "os/cwd",
        "os/wait",
        "os/pid",
        "os/ppid",
        "os/current-exe",
        "os/watch-process",
        "os/watch-signal",
        "os/environ",
        "os/isatty",
        "os/tty-size",
        "os/send",
        "os/recv",
        "os/recvfrom",
        "os/shutdown",
        "os/tls-upgrade",
        "os/watch-port",
        "os/clock-monotonic",
        "os/watch-cron",
        "os/fetch",
        "audio/decode",
        "gpu/device-close",
        "gpu/buffer-create",
        "gpu/texture-create",
        "gpu/sampler-create",
        "gpu/query-create",
        "gpu/shader-create",
        "gpu/pipeline-create",
        "gpu/bind-group-create",
        "gpu/release",
    ];
    expected.sort_unstable();
    assert_eq!(
        handle_calls, expected,
        "only the handle and clock calls need nothing"
    );
    assert_eq!(
        os_grant_needs(OsOp::Rename),
        [
            OsGrantNeed::Fs {
                access: FsMode::Remove,
                path: 0
            },
            OsGrantNeed::Fs {
                access: FsMode::Create,
                path: 1
            }
        ]
    );
    assert_eq!(
        os_grant_needs(OsOp::DnsResolve),
        [OsGrantNeed::Net {
            access: vec![NetKind::Tcp, NetKind::Udp],
            host: 0,
            port: None
        }]
    );
    assert_ne!(
        os_grant_needs(OsOp::ReadFile),
        os_grant_needs(OsOp::WriteFile),
        "control: read and write differ"
    );
}

fn anet(host: NetPart, port: NetPart, kinds: &[NetKind]) -> OsGrants {
    OsGrants {
        anchored: AnchoredGrants {
            net: vec![AnchoredNetGrant {
                host,
                port,
                kinds: kinds.to_vec(),
            }],
            ..AnchoredGrants::default()
        },
        ..OsGrants::default()
    }
}

fn envp(name: &str) -> NetPart {
    NetPart::Anchor(GrantAnchor::Env(name.into()))
}

#[test]
fn a_listen_on_env_host_and_port_needs_the_anchored_net_grant() {
    let g = anet(envp("HOST"), envp("PORT"), &[NetKind::Listen]);
    let needs = call(
        OsOp::TcpListen,
        json!([{"anchor": {"env": "HOST"}}, {"anchor": {"env": "PORT"}}]),
    )
    .unwrap();
    assert_eq!(
        needs,
        vec![OsRequirement::NetAnchored {
            host: envp("HOST"),
            port: envp("PORT"),
            kinds: vec![NetKind::Listen]
        }]
    );
    assert!(g.allows(&needs[0]));
    let tcp = call(
        OsOp::TcpConnect,
        json!([{"anchor": {"env": "HOST"}}, {"anchor": {"env": "PORT"}}]),
    )
    .unwrap();
    assert!(!g.allows(&tcp[0]), "control: another kind");
    let mixed = call(
        OsOp::TcpListen,
        json!(["0.0.0.0", {"anchor": {"env": "PORT"}}]),
    )
    .unwrap();
    assert_eq!(
        mixed,
        vec![OsRequirement::NetAnchored {
            host: NetPart::Literal("0.0.0.0".into()),
            port: envp("PORT"),
            kinds: vec![NetKind::Listen]
        }]
    );
    assert!(
        !g.allows(&mixed[0]),
        "control: a literal host is not the env host"
    );
    assert!(anet(
        NetPart::Literal("0.0.0.0".into()),
        envp("PORT"),
        &[NetKind::Listen]
    )
    .allows(&mixed[0]));
    assert!(
        !g.allows(&OsRequirement::Net {
            host: "localhost".into(),
            port: 80,
            kinds: vec![NetKind::Listen]
        }),
        "control: a literal target"
    );
    assert_eq!(
        call(OsOp::TcpListen, json!([{"anchor": "cwd"}, 80])),
        Err(0),
        "a net part takes only an env anchor"
    );
    assert_eq!(
        call(
            OsOp::TcpListen,
            json!([{"anchor": {"env": "H"}, "path": "x"}, 80])
        ),
        Err(0)
    );
    assert_eq!(anchored_net_args(OsOp::Sendto), Some((2, 3)));
    assert_eq!(anchored_net_args(OsOp::ReadFile), None);
}

/// G-ORBITAL-CORE-228: an env host beside a plain grant on the same port is an optional override, as an fs env
/// anchor beside a `~/` entry is: unset, it is no problem, and the plain grant still stands.
#[test]
fn an_unset_env_host_is_an_optional_override_when_a_plain_grant_gives_the_same_port_and_kinds() {
    let with_default = |target: &str, plain: &[NetKind], anchored: &[NetKind], port: NetPart| OsGrants {
        net: vec![NetGrant { target: target.into(), kinds: plain.to_vec() }],
        ..anet(envp("LMSTUDIO_HOST"), port, anchored)
    };
    let lit = |p: &str| NetPart::Literal(p.into());
    let g = with_default("127.0.0.1:1234", &[NetKind::Tcp], &[NetKind::Tcp], lit("1234"));
    let (resolved, problems) = g.resolve_anchors(&boot(None, &[]));
    assert!(problems.is_empty(), "{problems:?}");
    assert!(resolved.net_allows("127.0.0.1", 1234, NetKind::Tcp), "the plain grant still stands");
    let (set, problems) = g.resolve_anchors(&boot(None, &[("LMSTUDIO_HOST", "10.0.0.5")]));
    assert!(problems.is_empty() && set.net_allows("10.0.0.5", 1234, NetKind::Tcp), "control: set, it grants its host");
    let (_, problems) = g.resolve_anchors(&boot(None, &[("LMSTUDIO_HOST", "")]));
    assert!(problems.is_empty(), "edge: an empty variable is unset");
    let (_, problems) = with_default("127.0.0.1:1235", &[NetKind::Tcp], &[NetKind::Tcp], lit("1234")).resolve_anchors(&boot(None, &[]));
    assert!(problems.len() == 1 && problems[0].message.contains("LMSTUDIO_HOST is unset"), "control: another port: {problems:?}");
    let (_, problems) = with_default("127.0.0.1:1234", &[NetKind::Tcp], &[NetKind::Tcp, NetKind::Listen], lit("1234")).resolve_anchors(&boot(None, &[]));
    assert_eq!(problems.len(), 1, "control: the plain grant gives fewer kinds");
    let (_, problems) = with_default("127.0.0.1:1234", &[NetKind::Tcp], &[NetKind::Tcp], envp("PORT")).resolve_anchors(&boot(None, &[]));
    assert_eq!(problems.len(), 1, "edge: an unset port anchor is no override");
    let (_, problems) = anet(envp("LMSTUDIO_HOST"), lit("1234"), &[NetKind::Tcp]).resolve_anchors(&boot(None, &[]));
    assert_eq!(problems.len(), 1, "control: no plain grant beside it");
}

#[test]
fn an_anchored_net_grant_resolves_at_boot_and_an_unset_part_grants_nothing() {
    let g = anet(envp("HOST"), envp("PORT"), &[NetKind::Listen]);
    let (resolved, problems) =
        g.resolve_anchors(&boot(None, &[("HOST", "127.0.0.1"), ("PORT", "8080")]));
    assert!(problems.is_empty(), "{problems:?}");
    assert!(resolved.net_allows("127.0.0.1", 8080, NetKind::Listen));
    assert!(
        !resolved.net_allows("127.0.0.1", 8081, NetKind::Listen),
        "control: another port"
    );
    let (v6, _) = g.resolve_anchors(&boot(None, &[("HOST", "::1"), ("PORT", "9")]));
    assert!(v6.net_allows("::1", 9, NetKind::Listen));
    let (none, problems) = g.resolve_anchors(&boot(None, &[("HOST", "127.0.0.1")]));
    assert!(
        none.net.is_empty() && problems.len() == 1 && problems[0].message.contains("PORT is unset"),
        "{problems:?}"
    );
    let (bad, problems) = g.resolve_anchors(&boot(None, &[("HOST", "h"), ("PORT", "http")]));
    assert!(bad.net.is_empty() && problems[0].message.contains("not a port number"));
    let shapes = OsGrants {
        anchored: AnchoredGrants {
            net: vec![
                AnchoredNetGrant {
                    host: NetPart::Literal("h".into()),
                    port: NetPart::Literal("1".into()),
                    kinds: vec![NetKind::Tcp],
                },
                AnchoredNetGrant {
                    host: NetPart::Anchor(GrantAnchor::Cwd),
                    port: envp("P"),
                    kinds: vec![NetKind::Tcp],
                },
                AnchoredNetGrant {
                    host: envp("H"),
                    port: NetPart::Literal("x".into()),
                    kinds: vec![NetKind::Tcp],
                },
                AnchoredNetGrant {
                    host: envp("H"),
                    port: envp("P"),
                    kinds: vec![],
                },
                AnchoredNetGrant {
                    host: envp("H"),
                    port: envp("P"),
                    kinds: vec![NetKind::Udp],
                },
            ],
            ..AnchoredGrants::default()
        },
        ..OsGrants::default()
    };
    let paths: Vec<String> = shapes
        .entry_problems()
        .into_iter()
        .map(|p| p.path)
        .collect();
    assert_eq!(
        paths,
        [
            "anchored.net[0]",
            "anchored.net[1]",
            "anchored.net[2]",
            "anchored.net[3]"
        ]
    );
    assert_eq!(g.atoms()[0].label, "net env HOST, env PORT listen");
}

#[test]
fn a_host_resolves_an_anchored_path_under_its_anchor_or_refuses_it() {
    let host = OsAnchors {
        start: Some(PathBuf::from("/work/p")),
        ..boot(Some("/opt/orb"), &[("D", "/srv/a")])
    };
    let at = |v: serde_json::Value| {
        AnchoredPath::from_value(&from_json_value::<Value>(&v).unwrap()).expect("anchored")
    };
    assert_eq!(
        host.resolve_path(&at(json!({"anchor": "cwd", "path": "docs/a.md"}))),
        Ok("/work/p/docs/a.md".into())
    );
    assert_eq!(
        host.resolve_path(&at(json!({"anchor": "exe-dir", "path": "agent/./cli.js"}))),
        Ok("/opt/orb/agent/cli.js".into())
    );
    assert_eq!(
        host.resolve_path(&at(json!({"anchor": {"env": "D"}}))),
        Ok("/srv/a".into())
    );
    assert_eq!(
        host.resolve_path(&at(json!({"anchor": "cwd", "path": "."}))),
        Ok("/work/p".into()),
        "`.` is the anchor itself"
    );
    assert_eq!(
        host.resolve_path(&at(json!({"anchor": "cwd", "path": "./docs"}))),
        Ok("/work/p/docs".into())
    );
    assert!(
        host.resolve_path(&at(json!({"anchor": "cwd", "path": "~/x"})))
            .is_err(),
        "edge: a home form is not relative"
    );
    assert!(
        host.resolve_path(&at(json!({"anchor": "cwd", "path": "../x"})))
            .is_err(),
        "edge: climbing above the anchor"
    );
    assert!(
        host.resolve_path(&at(json!({"anchor": "cwd", "path": "/etc/passwd"})))
            .is_err(),
        "edge: an absolute path is not relative"
    );
    assert!(
        host.resolve_path(&at(json!({"anchor": {"env": "UNSET"}, "path": "a"})))
            .is_err(),
        "edge: an unset variable"
    );
    assert!(
        AnchoredPath::from_value(&Value::String("cwd".into())).is_none(),
        "control: a string is not an anchored path"
    );
    let (resolved, problems) =
        anchored(vec![afs(GrantAnchor::Cwd, "docs/**")], Vec::new()).resolve_anchors(&host);
    assert!(problems.is_empty());
    assert!(resolved.fs_allows(Path::new("/work/p/docs/a.md"), FsMode::Read));
}

fn concat(pieces: &[&str]) -> SExpression {
    let mut items = vec![SExpression::String("str/concat".into())];
    items.extend(pieces.iter().map(|p| SExpression::String((*p).into())));
    SExpression::Array(items.into())
}

#[test]
fn a_concat_with_a_literal_directory_prefix_needs_the_tree_and_anything_else_is_computed() {
    let tree = os_requirements(OsOp::ReadFile, &[concat(&["/data/", "sub/", "@payload.p"])]);
    assert_eq!(
        tree,
        Ok(vec![OsRequirement::FsTree {
            root: "/data/sub/".into(),
            mode: FsMode::Read
        }])
    );
    let open = os_requirements(
        OsOp::Open,
        &[
            concat(&["/data/", "@payload.p"]),
            SExpression::String("w".into()),
        ],
    );
    assert_eq!(
        open,
        Ok(vec![OsRequirement::FsTree {
            root: "/data/".into(),
            mode: FsMode::Write
        }])
    );
    for computed in [
        concat(&["/data", "@payload.p"]),
        concat(&["@payload.p", "/x"]),
        concat(&["@config.root", "/", "@payload.p"]),
    ] {
        assert_eq!(os_requirements(OsOp::ReadFile, &[computed]), Err(0));
    }
    let deferring = os_requirements_deferring(
        OsOp::ReadFile,
        &[concat(&["@config.root", "/", "@payload.p"])],
        &|p| p.as_str().is_some_and(|s| s.starts_with("@config.")),
    );
    assert_eq!(deferring, Ok(vec![]));
}

#[test]
fn a_glob_with_a_concat_pattern_needs_the_tree_under_its_literal_directory_prefix() {
    let glob = |pieces: &[&str]| os_requirements(OsOp::Glob, &[concat(pieces)]);
    let repro = glob(&["/", "@payload.x", "/**/*.replay.goldens.json"]);
    assert_eq!(
        repro,
        Ok(vec![OsRequirement::FsTree {
            root: "/".into(),
            mode: FsMode::Read
        }])
    );
    assert!(fs_grants("/**", &[FsMode::Read]).allows(&repro.expect("repro")[0]));
    let under = glob(&["/etc/", "@payload.x", "/*.conf"]).expect("etc");
    assert!(!fs_grants("/data/**", &[FsMode::Read]).allows(&under[0]));
    assert!(fs_grants("/etc/**", &[FsMode::Read]).allows(&under[0]));
    assert_eq!(glob(&["@payload.x", "/**/*.json"]), Err(0));
    assert_eq!(glob(&["/data", "@payload.x"]), Err(0));
    assert_eq!(
        call(OsOp::Glob, json!(["/data/**/*.log"])),
        Ok(vec![fs_req("/data", FsMode::Read)]),
        "control: a literal pattern is unchanged"
    );
}

#[test]
fn a_tree_is_covered_only_by_a_double_star_grant_that_contains_its_root() {
    let need = |root: &str| OsRequirement::FsTree {
        root: root.into(),
        mode: FsMode::Read,
    };
    let g = fs_grants("/data/**", &[FsMode::Read]);
    assert!(g.allows(&need("/data/")));
    assert!(g.allows(&need("/data/sub/")));
    assert!(!g.allows(&need("/")));
    assert!(!g.allows(&need("/database/")));
    assert!(!g.allows(&need("/data/../etc/")));
    assert!(g.allows(&need("/data/../data/x/")));
    assert!(!g.allows(&need("data/")));
    assert!(!fs_grants("/data/*", &[FsMode::Read]).allows(&need("/data/")));
    assert!(!fs_grants("/data/**/x", &[FsMode::Read]).allows(&need("/data/x/")));
    assert!(!fs_grants("/data/**", &[FsMode::Write]).allows(&need("/data/")));
    assert!(fs_grants("/**", &[FsMode::Read]).allows(&need("/")));
}

#[test]
fn a_grant_naming_an_unknown_family_or_field_is_refused() {
    assert!(from_json_value::<OsGrants>(&json!({"files": [{"glob": "/tmp/**", "modes": ["read"]}]}))
    .is_err());
    assert!(from_json_value::<OsGrants>(&json!({"fs": [{"glob": "/tmp/**", "modes": ["read"], "recursive": true}]}))
    .is_err());
    assert!(from_json_value::<OsGrants>(&json!({"anchored": {"files": []}})).is_err());
}

#[test]
fn control_known_families_and_fields_still_parse() {
    let grants = from_json_value::<OsGrants>(&json!({"fs": [{"glob": "/tmp/**", "modes": ["read"]}], "env": ["HOME"]}))
    .expect("known families parse");
    assert_eq!(
        grants,
        OsGrants {
            env: vec!["HOME".to_string()],
            ..fs_grants("/tmp/**", &[FsMode::Read])
        }
    );
}

#[test]
fn a_host_pattern_grant_matches_exactly_one_leading_label_at_its_port() {
    let grants = |target: &str| -> OsGrants {
        from_json_value(&json!({ "net": [{ "target": target, "kinds": ["tcp"] }] })).unwrap()
    };
    let pattern = grants("*.notify.windows.com:443");
    for host in ["db5.notify.windows.com", "DB5.Notify.Windows.COM", "a-b_1.notify.windows.com"] {
        assert!(pattern.net_allows(host, 443, NetKind::Tcp), "{host}");
    }
    for host in [
        "notify.windows.com",
        "evil.com",
        "a.b.notify.windows.com",
        "evilnotify.windows.com",
        "x.notify.windows.com.evil.com",
        "a.notify.windows.com.",
        ".notify.windows.com",
        "*.notify.windows.com",
        "a b.notify.windows.com",
        "a:1.notify.windows.com",
    ] {
        assert!(!pattern.net_allows(host, 443, NetKind::Tcp), "{host}");
    }
    assert!(!pattern.net_allows("db5.notify.windows.com", 80, NetKind::Tcp), "port");
    assert!(!pattern.net_allows("db5.notify.windows.com", 443, NetKind::Udp), "kind");
    assert!(pattern.net_names_host("db5.notify.windows.com", NetKind::Tcp));
    assert!(!pattern.net_names_host("evil.com", NetKind::Tcp));
    let exact = grants("db.internal:443");
    assert!(exact.net_allows("DB.internal", 443, NetKind::Tcp), "control: exact grants unchanged");
    assert!(!exact.net_allows("x.db.internal", 443, NetKind::Tcp), "control: exact is not a suffix");
}

mod static_check {
    use super::*;
    use crate::schema::OrbitalSchema;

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
        use crate::os_grants::static_check::NEEDS_RUNS;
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
        use crate::os_grants::static_check::TRAIT_BODIES_ANALYSED;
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
        let trait_def: crate::schema::TraitDefinition = from_json_value(&json!({
            "name": "Gated", "linkedEntity": "Widget",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "LOAD" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "LOAD", "guard": ["and", "@config.on", "@config.mode"], "effects": [["os/getenv", "GATED_VAR", {}]] },
                    { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["os/getenv", "OPEN_VAR", {}]] }
                ] }
        })).expect("trait parses");
        let knob_uses = crate::schema::config_use::KnobUses::of(&trait_def);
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

#[test]
fn an_unknown_fs_mode_is_refused_when_grants_are_decoded() {
    let refused = from_json_value::<OsGrants>(&json!({ "fs": [{ "glob": "/data/**", "modes": ["execute"] }] }));
    assert!(refused.is_err());
    let known: OsGrants = from_json_value(&json!({ "fs": [{ "glob": "/data/**", "modes": ["read", "meta"] }] }))
    .expect("known modes decode");
    assert_eq!(known.fs[0].modes, vec![FsMode::Read, FsMode::Meta]);
}

#[test]
fn the_grants_report_prints_codes_and_via_in_kebab_case_and_reads_back() {
    let finding = OsGrantFinding {
        code: OsGrantFindingCode::TargetNotStatic,
        orbital: Some("Runner".to_string()),
        call: Some("os/spawn".to_string()),
        entry: None,
        site: "Runner/T".to_string(),
        grant: None,
        app: None,
        argument: Some(1),
        via: Some(OsGrantVia::ConfigUnresolvable),
        bounded: None,
    };
    let report = OsGrantsReport {
        findings: vec![finding],
    };
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["findings"][0]["code"], "target-not-static");
    assert_eq!(json["findings"][0]["via"], "config-unresolvable");
    assert!(
        json["findings"][0].get("grant").is_none(),
        "an absent field is an absent key: {json}"
    );
    assert_eq!(
        from_json_value::<OsGrantsReport>(&json).unwrap(),
        report
    );
    let bad = json!({ "findings": [{ "code": "missing", "site": "s", "via": "elsewhere" }] });
    assert!(
        from_json_value::<OsGrantsReport>(&bad).is_err(),
        "control: an unknown via is refused"
    );
}

#[test]
fn a_grant_table_answers_each_orbital_with_its_own_set_plus_the_app_level() {
    let schema: crate::schema::OrbitalSchema = from_json_value(&json!({
        "name": "p", "version": "1.0.0",
        "osGrants": {"stdio": ["out"]},
        "orbitals": [
            {"name": "A", "entity": {"name": "E", "fields": []}, "traits": [], "pages": [], "osGrants": {"exec": ["git"]}},
            {"name": "B", "entity": {"name": "F", "fields": []}, "traits": [], "pages": []}
        ]
    }))
    .expect("schema");
    let mut table = OsGrantTable::default();
    table.register(&schema);
    let git = OsRequirement::Exec { command: "git".to_string() };
    let out = OsRequirement::Stdio { kind: StdioKind::Out };
    assert!(table.allows(Some("A"), &git) && table.allows(Some("A"), &out));
    assert!(!table.allows(Some("B"), &git) && table.allows(Some("B"), &out));
    assert!(!table.allows(None, &git) && table.allows(None, &out), "no orbital named: the app level alone");
    assert!(!table.allows(Some("Nobody"), &git), "an unregistered orbital holds the app level alone");
    assert!(table.declared().exec_allows("git"), "the declared union is for reports");
    assert!(OsGrantTable::default().is_empty() && !table.is_empty());
}

#[test]
fn a_home_that_is_relative_empty_or_holds_a_glob_character_leaves_the_tilde_anchor_unavailable() {
    use std::ffi::OsString;
    let home = |text: &str| usable_home(Some(OsString::from(text)));
    assert_eq!(home("/Users/a"), Some(PathBuf::from("/Users/a")), "control: an absolute plain home stands");
    assert_eq!(usable_home(None), None);
    for bad in ["", "relative/home", "/Users/*", "/Users/a?"] {
        assert_eq!(home(bad), None, "{bad:?}");
    }
    let anchors = OsAnchors { home: home("/Users/*"), ..OsAnchors::default() };
    let err = anchors.expand("~/notes").expect_err("no home to anchor to");
    assert!(err.contains("no home directory"), "{err}");
    let ok = OsAnchors { home: home("/Users/a"), ..OsAnchors::default() };
    assert_eq!(ok.expand("~/notes"), Ok(Some(PathBuf::from("/Users/a/notes"))));
}

#[test]
fn an_exec_entry_is_a_bare_name_or_an_absolute_path_and_exe_takes_no_path() {
    let problems = |exec: &[&str]| OsGrants { exec: exec.iter().map(|c| c.to_string()).collect(), ..OsGrants::default() }.entry_problems();
    assert!(problems(&["git", "/usr/bin/git"]).is_empty(), "control: a bare name and an absolute path stand");
    for bad in ["bin/git", "./git", "../git", "/usr/*/git", "/usr/../bin/git"] {
        let found = problems(&[bad]);
        assert_eq!(found.len(), 1, "{bad:?}: {found:?}");
        assert!(found[0].message.contains(bad), "the problem names the entry: {found:?}");
    }
    let exe = |path: Option<&str>| anchored(Vec::new(), vec![aexec(GrantAnchor::Exe, path)]).entry_problems();
    assert!(exe(None).is_empty(), "control: exe alone names the running binary");
    assert_eq!(exe(Some("orb")).len(), 1);
    assert_eq!(anchored(vec![afs(GrantAnchor::Exe, "x")], Vec::new()).entry_problems().len(), 1, "exe is not a directory anchor");
}

#[test]
fn a_spawn_that_sets_path_needs_the_path_env_grant_and_another_literal_variable_needs_none() {
    let needs = |env: serde_json::Value| call(OsOp::Spawn, json!(["git", [], {"env": env}])).unwrap();
    assert_eq!(needs(json!({"PATH": "/usr/bin"})), vec![OsRequirement::Exec { command: "git".into() }, OsRequirement::Env { name: "PATH".into() }]);
    assert_eq!(needs(json!({"FOO": null})), vec![OsRequirement::Exec { command: "git".into() }, OsRequirement::Env { name: "FOO".into() }]);
    assert_eq!(needs(json!({"FOO": "x"})), vec![OsRequirement::Exec { command: "git".into() }], "control");
}

#[test]
fn exe_resolves_to_the_running_binary_only_for_a_command() {
    let anchors = OsAnchors { exe: Some(PathBuf::from("/opt/orb/orb")), ..OsAnchors::default() };
    assert_eq!(anchors.resolve_path(&AnchoredPath { anchor: GrantAnchor::Exe, path: None }), Ok("/opt/orb/orb".to_string()));
    assert!(anchors.resolve_path(&AnchoredPath { anchor: GrantAnchor::Exe, path: Some("x".into()) }).is_err());
    assert!(anchors.anchor_segments(&GrantAnchor::Exe).is_err(), "never a directory");
    assert!(OsAnchors::default().resolve_path(&AnchoredPath { anchor: GrantAnchor::Exe, path: None }).is_err(), "a host that cannot name it resolves nothing");
    let relative = OsAnchors { exe: Some(PathBuf::from("orb")), ..OsAnchors::default() };
    assert!(relative.exe_path().is_err(), "a relative executable path is not guessed");
}

#[test]
fn the_target_positions_are_the_ones_the_operator_table_grants_on() {
    assert_eq!(requirement_target_positions(OsOp::TcpConnect), vec![0, 1]);
    assert_eq!(requirement_target_positions(OsOp::Spawn), vec![0]);
    assert_eq!(requirement_target_positions(OsOp::ReadFile), vec![0]);
    assert!(requirement_target_positions(OsOp::Close).is_empty(), "control: a handle call names no target");
}

fn grants_of(value: serde_json::Value) -> OsGrants {
    from_json_value(&value).expect("grants")
}

#[test]
fn a_guest_is_covered_only_by_grants_the_asker_holds() {
    let asker = grants_of(json!({
        "fs": [{ "glob": "/data/**", "modes": ["read", "write"] }],
        "net": [{ "target": "example.com:443", "kinds": ["tcp"] }],
        "env": ["HOME"],
        "mem": [{ "target": "shared:4096", "kinds": ["create", "atomic"] }],
        "kernel": [{ "target": "apply:math/*", "kinds": ["call"] }, { "target": "guest", "kinds": ["spawn"] }],
        "kv": { "cache*": ["read"] }
    }));
    let within = grants_of(json!({
        "fs": [{ "glob": "/data/logs/*.txt", "modes": ["read"] }],
        "net": [{ "target": "example.com:443", "kinds": ["tcp"] }],
        "env": ["HOME"],
        "mem": [{ "target": "shared:1024", "kinds": ["atomic"] }],
        "kernel": [{ "target": "apply:math/add", "kinds": ["call"] }],
        "kv": { "cache1": ["read"] }
    }));
    assert_eq!(covers(&asker, &within), Ok(()));
    assert_eq!(covers(&asker, &OsGrants::default()), Ok(()), "control: a guest with no grants is always covered");
    let beyond = grants_of(json!({
        "fs": [{ "glob": "/data/logs/*.txt", "modes": ["read", "remove"] }, { "glob": "/etc/**", "modes": ["read"] }],
        "net": [{ "target": "example.com:80", "kinds": ["tcp"] }],
        "env": ["PATH"],
        "mem": [{ "target": "shared:8192", "kinds": ["atomic"] }],
        "kernel": [{ "target": "apply:str/concat", "kinds": ["call"] }],
        "kv": { "cache1": ["write"] },
        "sys": ["cpu"]
    }));
    let missing = covers(&asker, &beyond).expect_err("the guest asks for more");
    assert_eq!(
        missing,
        vec![
            "fs \"/data/logs/*.txt\" [remove]".to_string(),
            "fs \"/etc/**\" [read]".to_string(),
            "net \"example.com:80\" [tcp]".to_string(),
            "env \"PATH\"".to_string(),
            "sys [cpu]".to_string(),
            "mem \"shared:8192\" [atomic]".to_string(),
            "kernel \"apply:str/concat\" [call]".to_string(),
            "kv \"cache1\" [write]".to_string(),
        ]
    );
}

#[test]
fn a_glob_the_asker_cannot_be_shown_to_contain_is_not_covered() {
    let asker = grants_of(json!({ "fs": [{ "glob": "/data/*.txt", "modes": ["read"] }] }));
    let wider = grants_of(json!({ "fs": [{ "glob": "/data/**", "modes": ["read"] }] }));
    assert!(covers(&asker, &wider).is_err(), "a recursive guest glob is wider than a one-segment asker glob");
    let climbing = grants_of(json!({ "fs": [{ "glob": "/data/../etc/*.txt", "modes": ["read"] }] }));
    assert!(covers(&asker, &climbing).is_err(), "a `..` segment is never shown contained");
    let home = grants_of(json!({ "fs": [{ "glob": "~/data/a.txt", "modes": ["read"] }] }));
    assert!(covers(&asker, &home).is_err(), "control: another anchor");
}

#[test]
fn a_drive_headed_anchor_renders_as_the_host_names_it_and_as_a_rooted_glob() {
    let drive: Vec<String> = ["C:", "Users", "r", ".almadar"].map(String::from).to_vec();
    assert_eq!(host_rooted(&drive, Some("derived/**")), "C:/Users/r/.almadar/derived/**");
    assert_eq!(rooted(&drive, Some("derived/**")), "/C:/Users/r/.almadar/derived/**");
    let posix: Vec<String> = ["home", "r"].map(String::from).to_vec();
    assert_eq!(host_rooted(&posix, Some("x")), "/home/r/x");
    assert_eq!(rooted(&posix, Some("x")), "/home/r/x");
    assert_eq!(rooted(&[], None), "/");
    let lower: Vec<String> = ["c:", "x"].map(String::from).to_vec();
    assert_eq!(host_rooted(&lower, None), "/c:/x", "only the normalized upper-case drive segment is a drive");
}

#[cfg(unix)]
#[test]
fn posix_paths_normalize_as_before_and_never_climb_above_the_root() {
    assert_eq!(normalized_segments(Path::new("/a/b/../c")), Some(vec!["a".to_string(), "c".to_string()]));
    assert_eq!(normalized_segments(Path::new("/a/..")), Some(vec![]));
    assert_eq!(normalized_segments(Path::new("/..")), None);
    assert_eq!(normalized_segments(Path::new("a/b")), None);
    assert!(!allows(&fs_grants("/C:/x/**", &[FsMode::Read]), "C:/x/a", FsMode::Read), "not a drive path off Windows");
}

#[cfg(windows)]
#[test]
fn a_drive_rooted_windows_path_is_its_drive_then_its_segments() {
    let seg = |p: &str| normalized_segments(Path::new(p));
    let expect = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(seg(r"C:\Users\r\.almadar"), expect(&["C:", "Users", "r", ".almadar"]));
    assert_eq!(seg("c:/Users/r"), expect(&["C:", "Users", "r"]));
    assert_eq!(seg(r"\\?\C:\Users"), expect(&["C:", "Users"]));
    assert_eq!(seg(r"C:\a\..\b"), expect(&["C:", "b"]));
    assert_eq!(seg(r"C:\.."), None, "never climbs above the drive");
    assert_eq!(seg(r"C:relative"), None, "drive-relative");
    assert_eq!(seg(r"\\server\share\x"), None, "UNC");
    assert_eq!(seg(r"\\.\pipe\x"), None, "device");

    let grants = fs_grants("/C:/Users/r/.almadar/derived/**", &[FsMode::Write]);
    assert!(allows(&grants, r"C:\Users\r\.almadar\derived\a", FsMode::Write));
    assert!(allows(&grants, "C:/Users/r/.almadar/derived/a", FsMode::Write));
    assert!(!allows(&grants, r"D:\Users\r\.almadar\derived\a", FsMode::Write), "other drive");
    assert!(!allows(&grants, r"C:\Users\r\.almadar\other", FsMode::Write), "outside the grant");
    assert!(!allows(&grants, r"C:\Users\r\.almadar\derived\..\..\x", FsMode::Write), "climbs out");

    let host = boot(None, &[("D", r"C:\Users\r\.almadar\derived")]);
    let at = |v: serde_json::Value| {
        AnchoredPath::from_value(&from_json_value::<Value>(&v).unwrap()).expect("anchored")
    };
    assert_eq!(host.resolve_path(&at(json!({"anchor": {"env": "D"}, "path": "a"}))), Ok("C:/Users/r/.almadar/derived/a".to_string()));
    let granted = anchored(vec![AnchoredFsGrant { anchor: GrantAnchor::Env("D".into()), glob: "**".into(), modes: vec![FsMode::Write] }], vec![]);
    let (grants, problems) = granted.resolve_anchors(&host);
    assert!(problems.is_empty(), "{problems:?}");
    assert!(grants.fs_allows(Path::new("C:/Users/r/.almadar/derived/a"), FsMode::Write));
    assert!(!grants.fs_allows(Path::new("C:/Users/r/.almadar/a"), FsMode::Write), "outside the anchor");
}

#[test]
fn narrow_keeps_only_what_the_asker_holds_of_each_declared_grant() {
    let asker = grants_of(json!({
        "env": ["HOME"],
        "net": [{ "target": "*.github.com:443", "kinds": ["tcp"] }],
        "fs": [{ "glob": "/data/**", "modes": ["read"] }],
        "kernel": [{ "target": "guest", "kinds": ["spawn"] }]
    }));
    let declared = grants_of(json!({
        "env": ["HOME", "OPENAI_API_KEY"],
        "net": [{ "target": "api.github.com:443", "kinds": ["tcp"] }, { "target": "api.openai.com:443", "kinds": ["tcp"] }],
        "fs": [{ "glob": "/data/notes/**", "modes": ["read", "write"] }],
        "exec": ["git"]
    }));
    let narrowed = narrow(&asker, &declared);
    assert_eq!(narrowed, grants_of(json!({
        "env": ["HOME"],
        "net": [{ "target": "api.github.com:443", "kinds": ["tcp"] }],
        "fs": [{ "glob": "/data/notes/**", "modes": ["read"] }]
    })));
    assert_eq!(covers(&asker, &narrowed), Ok(()));
}

#[test]
fn control_narrow_of_what_the_asker_fully_holds_is_unchanged_and_of_nothing_is_nothing() {
    let asker = grants_of(json!({ "env": ["HOME", "PATH"], "exec": ["git"] }));
    let declared = grants_of(json!({ "env": ["PATH"], "exec": ["git"] }));
    assert_eq!(narrow(&asker, &declared), declared);
    assert_eq!(narrow(&OsGrants::default(), &declared), OsGrants::default());
}

/// Owner ruling 2026-11-24 (a composed atom's grant carries): a guest keeps the worklist grant its program declares,
/// since a `kernel/submit` queue-back command reorders only that guest's own worklist. std-rasm-stack declares it, so every Rasm page a
/// launchpad opens with `declared` failed to start when the opener did not hold it.
#[test]
fn narrow_keeps_the_guests_own_worklist_grant() {
    let asker = grants_of(json!({ "kernel": [{ "target": "guest", "kinds": ["spawn", "declared"] }] }));
    let declared = grants_of(json!({ "kernel": [{ "target": "queue", "kinds": ["reorder"] }] }));
    assert_eq!(narrow(&asker, &declared), declared);
    assert_eq!(narrow(&OsGrants::default(), &declared), declared);
}

#[test]
fn control_narrow_still_drops_the_kernel_grants_that_reach_past_the_guest() {
    let declared = grants_of(json!({ "kernel": [
        { "target": "queue", "kinds": ["reorder"] },
        { "target": "guest", "kinds": ["spawn"] },
        { "target": "introspect", "kinds": ["read"] },
        { "target": "apply:os/*", "kinds": ["call"] }
    ] }));
    assert_eq!(
        narrow(&OsGrants::default(), &declared),
        grants_of(json!({ "kernel": [{ "target": "queue", "kinds": ["reorder"] }] }))
    );
}

#[test]
fn union_adds_the_passed_set_to_the_narrowed_one_without_duplicates() {
    let a = grants_of(json!({ "env": ["HOME"] }));
    let b = grants_of(json!({ "env": ["HOME", "AUTH_EMULATOR_HOST"] }));
    assert_eq!(union(&a, &b), grants_of(json!({ "env": ["HOME", "AUTH_EMULATOR_HOST"] })));
}

fn origins(list: &[&str]) -> Vec<String> {
    list.iter().map(|origin| origin.to_string()).collect()
}

#[test]
fn narrowing_egress_keeps_only_the_origins_the_opener_holds() {
    let held = origins(&["https://api.example.com"]);
    let declared = origins(&["https://api.example.com", "https://evil.example.com"]);
    assert_eq!(narrow_egress(&held, &declared), origins(&["https://api.example.com"]));
}

#[test]
fn edge_narrowing_egress_matches_scheme_host_and_port_exactly() {
    let held = origins(&["https://api.example.com"]);
    let declared = origins(&["http://api.example.com", "https://api.example.com:8443", "https://api.example.com"]);
    assert_eq!(narrow_egress(&held, &declared), origins(&["https://api.example.com"]));
    assert!(narrow_egress(&[], &declared).is_empty(), "an opener holding none gives none");
}

#[test]
fn a_program_with_no_egress_declared_stays_without_after_narrowing() {
    let mut schema: crate::schema::types::OrbitalSchema = from_json_value(&json!({ "name": "p", "typeContractVersion": 1, "orbitals": [] })).unwrap();
    narrow_program_egress(&mut schema, &origins(&["https://api.example.com"]));
    assert_eq!(schema.egress, None);
}

#[test]
fn a_computed_gpu_command_list_may_use_every_command_kind() {
    let gpu = |kind| OsRequirement::Gpu { kind };
    assert_eq!(
        os_possible_uses(OsOp::GpuSubmit, &exprs(json!(["@device", "@entity.commands"]))),
        vec![gpu(GpuKind::Compute), gpu(GpuKind::Render), gpu(GpuKind::Readback)]
    );
    assert_eq!(
        os_possible_uses(OsOp::GpuSubmit, &exprs(json!(["@device", [{"compute": {}}]]))),
        Vec::new(),
        "control: a literal list names what it needs, so it may use nothing more"
    );
    assert_eq!(
        os_possible_uses(OsOp::GpuSubmit, &exprs(json!(["@device", ["array/concat", [{"compute": {}}], "@entity.more"]]))),
        vec![gpu(GpuKind::Compute), gpu(GpuKind::Render), gpu(GpuKind::Readback)],
        "a list a call builds is not a literal"
    );
}

fn env_knob_program(grants: serde_json::Value, knob_type: &str) -> crate::schema::OrbitalSchema {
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
    assert_eq!(ungranted.iter().map(|f| f.code).collect::<Vec<_>>(), vec![CONFIG_ENV_UNGRANTED]);
    assert_eq!((ungranted[0].knob.as_str(), ungranted[0].variable.as_str()), ("dir", "S3_DATA_DIR"));
}

#[test]
fn open_refusals_name_passed_grants_and_env_names_the_opener_does_not_hold() {
    let held = OsGrants { env: vec!["SHARED".to_string()], ..fs_grants("/data/**", &[FsMode::Read]) };
    assert!(open_refusals(&held, None, &["SHARED"]).is_empty());
    assert!(open_refusals(&held, Some(&fs_grants("/data/x", &[FsMode::Read])), &[]).is_empty());
    let refused = open_refusals(&held, Some(&fs_grants("/etc/**", &[FsMode::Read])), &[]);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(open_refusals(&held, None, &["SHARED", "OTHER"]), vec!["env \"OTHER\"".to_string()]);
}
