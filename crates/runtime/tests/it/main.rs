//! One test binary for the runtime integration suites (P-036). Each EXEC family keeps its directory.
#![recursion_limit = "256"]

#[path = "../support/mod.rs"]
mod support;

#[path = "../compile_fail/main.rs"]
mod compile_fail;
#[path = "../contracts/main.rs"]
mod contracts;
#[path = "../exec_agent/main.rs"]
mod exec_agent;
#[path = "../exec_conc/main.rs"]
mod exec_conc;
#[path = "../exec_data/main.rs"]
mod exec_data;
#[path = "../exec_dist/main.rs"]
mod exec_dist;
#[path = "../exec_eval/main.rs"]
mod exec_eval;
#[path = "../exec_fetch/main.rs"]
mod exec_fetch;
#[path = "../exec_http/main.rs"]
mod exec_http;
#[path = "../exec_queue/main.rs"]
mod exec_queue;
#[path = "../exec_render/main.rs"]
mod exec_render;
#[path = "../exec_seed/main.rs"]
mod exec_seed;
#[path = "../exec_step/main.rs"]
mod exec_step;
#[path = "../exec_store/main.rs"]
mod exec_store;
#[path = "../exec_tick/main.rs"]
mod exec_tick;
#[path = "../host_effects.rs"]
mod host_effects;

#[test]
fn the_kernel_answers_what_a_painter_does_with_each_frame_delta() {
    use orbital_core_runtime::effects::{FrameDelta, FrameOp};
    use orbital_core_runtime::kernel::client_fold::{paint_admits, PaintAdmission, Painted};
    let delta = |session: &str, from, to, snapshot: bool| FrameDelta {
        session: Some(session.to_string()),
        from,
        to,
        ops: if snapshot { vec![FrameOp::Clear] } else { vec![FrameOp::Del { frame: "F".into() }] },
        ..Default::default()
    };
    let at = |version| Painted { session: Some("$program".to_string()), version, epoch: None };
    for (painted, delta, answer) in [
        (Painted::default(), delta("$program", 0, 1, false), PaintAdmission::Applied),
        (at(2), delta("$program", 1, 2, false), PaintAdmission::Stale),
        (at(2), delta("$program", 0, 1, true), PaintAdmission::Stale),
        (at(2), delta("$program", 1, 3, false), PaintAdmission::Applied),
        (at(1), delta("$program", 3, 4, false), PaintAdmission::Gap),
        (at(1), delta("$program", 0, 4, true), PaintAdmission::Applied),
        (at(5), delta("other", 5, 6, false), PaintAdmission::Gap),
        (at(5), delta("other", 0, 1, true), PaintAdmission::Applied),
    ] {
        assert_eq!(paint_admits(&painted, &delta), answer, "{painted:?} {delta:?}");
    }
    let epoch = |life| orbital_core_runtime::effects::frame_delta::FrameEpoch { boot: 1, life };
    let painted = Painted { epoch: Some(epoch(1)), ..at(5) };
    for (life, snapshot, answer) in [
        (2, true, PaintAdmission::Applied),
        (2, false, PaintAdmission::Gap),
        (0, true, PaintAdmission::Stale),
        (1, true, PaintAdmission::Stale),
    ] {
        let delta = FrameDelta { epoch: Some(Box::new(epoch(life))), ..delta("$program", 0, 1, snapshot) };
        assert_eq!(paint_admits(&painted, &delta), answer, "{painted:?} {delta:?}");
    }
}
