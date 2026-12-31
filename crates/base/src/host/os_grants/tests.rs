use crate::json_value::from_json_value;
use super::*;
use super::requirements::{ffi_need, gpu_need, kernel_need, mem_need, need_of};
use serde_json::json;
use crate::num_width::NumWidth;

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
fn a_guests_home_cwd_is_resolved_or_refused() {
    let homed = OsAnchors { home: Some("/h".into()), ..OsAnchors::default() };
    assert_eq!(homed.guest_cwd("~/x").as_deref(), Ok("/h/x"));
    assert_eq!(homed.guest_cwd("~").as_deref(), Ok("/h"));
    assert!(OsAnchors::default().guest_cwd("~/x").is_err(), "no home: refused, never a directory named ~");
    assert_eq!(OsAnchors::default().guest_cwd("/w").as_deref(), Ok("/w"), "control: a path that needs no home");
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

#[cfg(windows)]
#[test]
fn a_variable_is_named_whatever_its_case_and_a_command_by_its_extension() {
    let env = EnvSnapshot::from_pairs([("Path".to_string(), r"C:\bin".to_string())]);
    assert_eq!(env.get("PATH"), Some(r"C:\bin"));
    let set = env.overlaid(&[("PATH".to_string(), Some(r"D:\bin".to_string()))]);
    assert_eq!(set.pairs().collect::<Vec<_>>(), vec![("PATH", r"D:\bin")], "one variable, not two");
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


#[test]
fn open_refusals_name_passed_grants_and_env_names_the_opener_does_not_hold() {
    let held = OsGrants { env: vec!["SHARED".to_string()], ..fs_grants("/data/**", &[FsMode::Read]) };
    assert!(open_refusals(&held, None, &["SHARED"]).is_empty());
    assert!(open_refusals(&held, Some(&fs_grants("/data/x", &[FsMode::Read])), &[]).is_empty());
    let refused = open_refusals(&held, Some(&fs_grants("/etc/**", &[FsMode::Read])), &[]);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(open_refusals(&held, None, &["SHARED", "OTHER"]), vec!["env \"OTHER\"".to_string()]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeKind {
    Look,
    Touch,
}

named_kinds!(ProbeKind { Look => "look", Touch => "touch" });

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeGrant {
    target: String,
    kinds: Vec<ProbeKind>,
}

grant_family!("probe", ProbeGrant, ProbeKind, ProbeTarget, probe_target {
    Eye => "eye" [Look],
    Hand => "hand" [Touch],
});

#[test]
fn fourth_family_added_by_one_line_unions_atoms_and_validates() {
    let probe = |target: &str, kinds: &[ProbeKind]| ProbeGrant { target: target.to_string(), kinds: kinds.to_vec() };
    let mut held = vec![probe("eye", &[ProbeKind::Look])];
    super::matching::family_union(&mut held, &[probe("eye", ProbeKind::ALL), probe("hand", &[ProbeKind::Touch])]);
    assert_eq!(held, vec![probe("eye", ProbeKind::ALL), probe("hand", &[ProbeKind::Touch])]);

    let mut atoms = Vec::new();
    super::entries::family_atoms(&held, |path, label, entry: ProbeGrant| atoms.push((path, label, entry.kinds.len())));
    assert_eq!(atoms.len(), 3);
    assert_eq!(atoms[2], ("probe[1]".to_string(), format!("probe {:?} {}", "hand", ProbeKind::Touch.name()), 1));

    let mut problems = Vec::new();
    super::entries::family_problems(&[probe("nose", &[])], &mut |path, message| problems.push((path, message)));
    super::entries::family_problems(&held, &mut |path, message| problems.push((path, message)));
    assert_eq!(
        problems,
        vec![
            ("probe[0]".to_string(), "\"nose\" is not `eye` or `hand`".to_string()),
            ("probe[0]".to_string(), "\"nose\" grants no kind".to_string()),
            ("probe[0]".to_string(), "\"eye\" does not grant `touch`; `touch` is a `hand` kind".to_string()),
        ]
    );
    assert_eq!(probe_target("eye"), Some(ProbeTarget::Eye));
    assert!(ProbeGrant::allows(&held, ProbeKind::Touch));
    assert!(!ProbeGrant::allows(&[probe("eye", &[ProbeKind::Touch])], ProbeKind::Touch), "control: a kind under another target");
}

#[test]
fn is_empty_answers_without_cloning_and_agrees_per_family() {
    assert!(OsGrants::default().is_empty());
    let none = OsGrants::default;
    let anchored = |anchored: AnchoredGrants| OsGrants { anchored, ..none() };
    let singles = [
        ("fs", OsGrants { fs: vec![FsGrant { glob: "/a".into(), modes: vec![FsMode::Read] }], ..none() }),
        ("exec", OsGrants { exec: vec!["git".into()], ..none() }),
        ("net", OsGrants { net: vec![NetGrant { target: "a:1".into(), kinds: vec![NetKind::Tcp] }], ..none() }),
        ("env", OsGrants { env: vec!["A".into()], ..none() }),
        ("stdio", OsGrants { stdio: vec![StdioKind::In], ..none() }),
        ("sys", OsGrants { sys: vec![SysKind::Cpu], ..none() }),
        ("desktop", OsGrants { desktop: vec![DesktopKind::Notify], ..none() }),
        ("dev", OsGrants { dev: vec![DevGrant { target: "irq:1".into(), kinds: vec![DevKind::Wait] }], ..none() }),
        ("mem", OsGrants { mem: vec![MemGrant { target: "arena:8".into(), kinds: vec![MemKind::Free] }], ..none() }),
        ("kernel", kernel_grants(&[("queue", &[KernelKind::Reorder])])),
        ("ffi", ffi_grants(&[("lib", "f", "() -> i32")])),
        ("gpu", gpu_grants("device:8", vec![GpuKind::Open])),
        ("proc", OsGrants { proc: vec![ProcGrant { target: "introspect".into(), kinds: vec![ProcKind::Read] }], ..none() }),
        ("sched", OsGrants { sched: vec![SchedGrant { target: "introspect".into(), kinds: vec![SchedKind::Read] }], ..none() }),
        ("clock", OsGrants { clock: vec![ClockGrant { target: "introspect".into(), kinds: vec![ClockKind::Read] }], ..none() }),
        ("credentials", OsGrants { credentials: vec![CredentialKind::Admin], ..none() }),
        ("kv", OsGrants { kv: BTreeMap::from([("s".to_string(), vec![KvMode::Read])]), ..none() }),
        ("anchored.fs", anchored(AnchoredGrants { fs: vec![AnchoredFsGrant { anchor: GrantAnchor::Cwd, glob: "a".into(), modes: vec![FsMode::Read] }], ..AnchoredGrants::default() })),
        ("anchored.exec", anchored(AnchoredGrants { exec: vec![AnchoredExec { anchor: GrantAnchor::Exe, path: None }], ..AnchoredGrants::default() })),
        (
            "anchored.net",
            anchored(AnchoredGrants {
                net: vec![AnchoredNetGrant { host: NetPart::Literal("a".into()), port: NetPart::Literal("1".into()), kinds: vec![NetKind::Tcp] }],
                ..AnchoredGrants::default()
            }),
        ),
    ];
    for (family, grants) in singles {
        assert!(!grants.is_empty(), "{family}");
    }
    let gated = ConfigGatedUse { need: apply("math/add"), knobs: vec!["k".into()] };
    assert!(OsGrants { config_gated: vec![gated], ..none() }.is_empty(), "a gated use grants nothing");
}

fn env_of(pairs: &[(&str, &str)]) -> EnvSnapshot {
    EnvSnapshot::from_pairs(pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())))
}

#[test]
fn a_windows_profile_is_the_home_a_program_reads() {
    let env = env_of(&[("USERPROFILE", r"C:\Users\ana")]).with_profile_as_home();
    assert_eq!(env.get("HOME"), Some(r"C:\Users\ana"));
    let empty = env_of(&[("HOME", ""), ("USERPROFILE", r"C:\Users\ana")]).with_profile_as_home();
    assert_eq!(empty.get("HOME"), Some(r"C:\Users\ana"));
}

#[test]
fn control_a_home_the_person_set_stands_and_none_is_made_up() {
    let set = env_of(&[("HOME", r"D:\home"), ("USERPROFILE", r"C:\Users\ana")]).with_profile_as_home();
    assert_eq!(set.get("HOME"), Some(r"D:\home"));
    assert_eq!(env_of(&[("PATH", r"C:\bin")]).with_profile_as_home().get("HOME"), None);
}
