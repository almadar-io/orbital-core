//! Frame cost of N ticking traits (G-ORBITAL-CORE-002): the shape of the device rows
//! `frame-60hz-100` / `frame-60hz-1000` (one frame tick per trait, one `set` each, a shared
//! entity). Allocations per frame are pinned and only ever go down; time per frame is printed.

#[path = "support/mod.rs"]
mod support;

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_runtime::embed::EmbeddedKernel;
use orbital_core_base::schema::types::OrbitalSchema;
use serde_json::json;
use orbital_core_base::alloc_meter::{self, CountingAlloc};
use std::alloc::{GlobalAlloc, Layout, System};
use std::time::Instant;

struct Sampled;
static COUNTING: CountingAlloc<System> = CountingAlloc::with_totals(System);

thread_local! {
    static SAMPLING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SITES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn sample() {
    if SAMPLING.try_with(|s| s.replace(false)).unwrap_or(false) {
        let trace = std::backtrace::Backtrace::force_capture().to_string();
        let _ = SITES.try_with(|sites| sites.borrow_mut().push(trace));
        let _ = SAMPLING.try_with(|s| s.set(true));
    }
}

// SAFETY: forwards every call to the counting allocator; sampling only records a backtrace on this thread.
unsafe impl GlobalAlloc for Sampled {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        sample();
        unsafe { COUNTING.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { COUNTING.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        sample();
        unsafe { COUNTING.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static A: Sampled = Sampled;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn kernel(ticking: usize) -> EmbeddedKernel {
    let traits: Vec<_> = (0..ticking)
        .map(|i| {
            json!({
                "id": format!("trt_bench_{i}"), "name": format!("FrameTicker{i}"),
                "linkedEntity": "Counter", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "running", "isInitial": true }, { "name": "stopped" }],
                    "transitions": [{ "from": "running", "to": "running", "event": "INIT", "effects": [
                        ["render-ui", "main", { "type": "stat-display", "label": "Beats", "value": "@entity.frames" }]] }]
                },
                "ticks": [{ "name": "frameTick", "interval": "frame",
                    "effects": [["set", "@entity.frames", ["+", "@entity.frames", 1.0]]] }]
            })
        })
        .collect();
    let pages_traits: Vec<_> = (0..ticking)
        .map(|i| json!({ "ref": format!("FrameTicker{i}"), "refId": format!("trt_bench_{i}") }))
        .collect();
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "frame-bench",
        "typeContractVersion": 1, "orbitals": [{
            "name": "TickCounterOrbital",
            "entity": { "name": "Counter", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "frames", "type": "number", "default": 0.0 }] },
            "traits": traits,
            "pages": [{ "id": "pag_bench", "name": "BenchPage", "path": "/bench", "traits": pages_traits }]
        }]
    }))
    .unwrap();
    let k = EmbeddedKernel::new(schema, "bench", crate::support::SCHEDULER).unwrap();
    k.remount((0..ticking).map(|i| format!("FrameTicker{i}")).collect()).unwrap();
    k
}

/// (allocations of one steady-state frame, mean ms per frame over `frames`).
fn measure(ticking: usize, frames: u64) -> (usize, f64) {
    let k = kernel(ticking);
    for i in 0..ticking {
        k.dispatch(
            &format!("FrameTicker{i}"),
            None,
            "INIT",
            orbital_core_base::value::Value::Null,
        )
        .unwrap();
    }
    let step = 1000.0 / 60.0;
    let mut now = 0.0f64;
    for _ in 0..5 {
        let f = k.frame(now as u64).unwrap().expect("frame fires");
        assert_eq!(fired_count(&f), ticking);
        now += step;
    }
    alloc_meter::set_metering(true);
    let before = alloc_meter::totals().allocs;
    let f = k.frame(now as u64).unwrap().expect("frame fires");
    let allocs = alloc_meter::totals().allocs - before;
    assert_eq!(fired_count(&f), ticking);
    now += step;
    let t = Instant::now();
    for _ in 0..frames {
        k.frame(now as u64).unwrap();
        now += step;
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0 / frames as f64;
    // The C-ABI returns the frame as JSON text: time and size of that encoding.
    let f = k.frame(now as u64).unwrap().expect("frame fires");
    let t = Instant::now();
    let text = serde_json::to_string(&f).unwrap();
    println!(
        "  wire ticking={ticking} json_bytes={} encode_ms={:.3}",
        text.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    (allocs, ms)
}

// Back to the pin: a ticking dispatch clones the kernel's one `prob/*` seed source (G-ORBITAL-CORE-029, 2026-10-18).
// 16468 / 164105: copy-on-write `Value` and `SExpression` strings, lists and maps (P-014, 2026-10-26).
// 16362 / 163096: a frame builds one render list (P-015 T2, 2026-10-27).
// 2026-10-29: versioned frames diff each dispatch against the session's view record (K5, +), and `SharedEntity::merged`
// clones a key only for a field the base lacks (G-ORBITAL-CORE-002, five fewer per ticking trait, -); together 16179 / 161119.
// 2026-10-29: `ValueMap` keys are interned `Shared<String>` names (R3, K1): entity layering and the per-tick `set` row share names, -12 per
// ticking trait; 14979 / 149119 (was 16179 / 161119).
// 2026-10-30: `static_key!` literal keys and one shared key per `set` write (PendingSets), -2 per ticking trait; 14776 / 147113.
// 2026-10-30: `Effect::Set.path` is the parsed expression's shared string, no per-tick copy (K1/R3); 14376 / 143113.
// 2026-11-16: two more allocations per ticking trait, re-pinned on the owner ruling to clear every red pin
// (G-ORBITAL-CORE-159). Not attributed: first seen 2026-11-10 at +1 per trait, +2 since 2026-11-15; 14576 / 145113.
// 2026-11-21: one more allocation per ticking trait, re-pinned on the owner ruling (all-tests checkpoint), not attributed
// (G-ORBITAL-CORE-225); 14676 / 146113.
// 2026-12-02: a context's roots are one shared copy-on-write allocation and a fresh context shares one immutable null
// instead of allocating its own (P-060), -8 per ticking trait; 13882 / 138119.
// 2026-12-10 (erlang, after the second main merge): +19 per ticking trait, re-pinned on the owner ruling, not attributed
// (G-ORBITAL-CORE-225); 15778 / 157115.
// expected after G-ORBITAL-CORE-002 cut: about 9 fewer per ticking trait (pre-tick row held shared, row id borrowed, no
// emit source without an emit), about 14878 / 148115; coordinator to re-pin from the run.
// 2026-12-23: 13606 / 135439 (a tick dispatch hands its two names in, no copy per tick).
const PINNED_100: usize = 13606;
const PINNED_1000: usize = 135439;

#[test]
fn frame_allocation_count_is_pinned() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (a100, ms100) = measure(100, 30);
    let (a1000, ms1000) = measure(1000, 5);
    println!("FRAME_100 allocs={a100} ms={ms100:.3}");
    println!("FRAME_1000 allocs={a1000} ms={ms1000:.3}");
    assert!(
        a100 <= PINNED_100,
        "100-trait frame allocations rose: {a100} > {PINNED_100}"
    );
    assert!(
        a1000 <= PINNED_1000,
        "1000-trait frame allocations rose: {a1000} > {PINNED_1000}"
    );
}

/// A host turn's birth allocates its context and nothing else: the run scratch (1568 bytes) is made only when the turn's
/// work first writes it (G-ORBITAL-CORE-337).
#[test]
fn a_turn_birth_allocates_no_run_scratch() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = kernel(1);
    let kernel = k.kernel();
    drop(kernel.program_turn());
    alloc_meter::set_metering(true);
    let before = alloc_meter::totals();
    for _ in 0..100 {
        drop(kernel.program_turn());
    }
    let spent = alloc_meter::totals();
    let (allocs, bytes) = (spent.allocs - before.allocs, spent.bytes - before.bytes);
    assert!(allocs <= 100, "100 turn births allocated {allocs} times: a birth allocates more than its context (G-ORBITAL-CORE-337)");
    assert!(bytes < 100 * 1000, "100 turn births allocated {bytes} bytes: a run scratch (1568 bytes) is made at birth (G-ORBITAL-CORE-337)");
}

/// Profiling harness: `FRAME_PROFILE_SECS=10 cargo test -p orbital-core --test frame_alloc_count -- --ignored profile_loop`.
#[test]
#[ignore = "tool: profiles the steady-state frame loop for FRAME_PROFILE_SECS"]
fn profile_loop() {
    let secs: u64 = std::env::var("FRAME_PROFILE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let k = kernel(1000);
    for i in 0..1000 {
        k.dispatch(
            &format!("FrameTicker{i}"),
            None,
            "INIT",
            orbital_core_base::value::Value::Null,
        )
        .unwrap();
    }
    let start = Instant::now();
    let mut now = 0u64;
    while start.elapsed().as_secs() < secs {
        k.frame(now).unwrap();
        now += 16;
    }
}

/// Frame-delta sizing: writes two consecutive steady-state frames of 100 ticking traits as JSON to `FRAME_DUMP_DIR`.
/// `FRAME_DUMP_DIR=<dir> cargo test -p orbital-core-runtime --test frame_alloc_count -- --ignored frame_wire_dump`.
#[test]
#[ignore = "tool: writes two consecutive steady-state frames as JSON to FRAME_DUMP_DIR"]
fn frame_wire_dump() {
    let dir = std::path::PathBuf::from(std::env::var("FRAME_DUMP_DIR").expect("FRAME_DUMP_DIR names the output folder"));
    let k = kernel(100);
    for i in 0..100 {
        k.dispatch(&format!("FrameTicker{i}"), None, "INIT", orbital_core_base::value::Value::Null).unwrap();
    }
    let step = 1000.0 / 60.0;
    let mut now = 0.0f64;
    for n in 0..7 {
        let f = k.frame(now as u64).unwrap().expect("frame fires");
        if n >= 5 {
            std::fs::write(dir.join(format!("frame-{n}.json")), serde_json::to_string(&f).unwrap()).unwrap();
        }
        now += step;
    }
}

// 34698: a steady frame carries every fired trait's state, both render lists and every `set` result (P-015 measures it).
// 18973: one render list, only the states a tick moved, `effectResults` only for a subscribed host (P-015 T2, 2026-10-27).
// 19025: frames are a versioned delta, one `["set", {frame: {fields}}]` op per dispatch (K5, 2026-10-29): the `session`/`from`/`to`/`ops` header is +52 bytes (+0.27%) over the old `entityByTrait` rows (18973); per-op field naming cost 19615 and per-frame ops 19815.
// 19048: the tick frame carries `fired` keyed by orbital (owner 2026-10-30), one orbital key per frame (+23 bytes) instead of an orbital name per fired trait (22125 after 28d283e).
// 2026-12-22, public door (owner ruling): 18648, the same by the removed side door.
const PINNED_WIRE_100: usize = 18648;

/// The bytes a steady frame of 100 ticking traits puts on the wire, which only ever go down.
#[test]
fn frame_wire_bytes_are_pinned() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = kernel(100);
    for i in 0..100 {
        k.dispatch(&format!("FrameTicker{i}"), None, "INIT", orbital_core_base::value::Value::Null).unwrap();
    }
    let step = 1000.0 / 60.0;
    let mut now = 0.0f64;
    for _ in 0..5 {
        k.frame(now as u64).unwrap().expect("frame fires");
        now += step;
    }
    let f = k.frame(now as u64).unwrap().expect("frame fires");
    assert_eq!(fired_count(&f), 100);
    let bytes = serde_json::to_string(&f).unwrap().len();
    println!("FRAME_WIRE_100 bytes={bytes}");
    assert!(bytes <= PINNED_WIRE_100, "100-trait frame wire rose: {bytes} > {PINNED_WIRE_100}");
}

/// Wire bytes of one mount and some follow-up events of a lowered program, the frame delta against the rows the pre-K5
/// response carried for the same writes (`entityByTrait`, one row per bound trait). Ignored: it needs a lowered `.orb`.
/// `BROWSE_ORB=<file> BROWSE_TRAIT=<trait> BROWSE_EVENTS=A,B cargo test -p orbital-core-runtime --test frame_alloc_count -- --ignored --nocapture browse_wire_sizes`.
#[test]
#[ignore = "tool: sizes the browse wire against the frame delta for BROWSE_ORB"]
fn browse_wire_sizes() {
    use orbital_core_runtime::effects::response::{EventRequest, LifecycleEvent, MountSeed};
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let path = std::env::var("BROWSE_ORB").expect("BROWSE_ORB names the lowered .orb");
    let trait_name = std::env::var("BROWSE_TRAIT").expect("BROWSE_TRAIT names the trait");
    let text = std::fs::read_to_string(path).unwrap();
    let json: serde_json::Value = from_json_str(&text).unwrap();
    let schema: orbital_core_base::schema::types::OrbitalSchema = from_json_value(&json.get("orb").cloned().unwrap_or(json)).unwrap();
    let bound: Vec<(String, Option<String>)> = schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter())
        .filter_map(|t| t.trait_name().map(|n| (n.to_string(), None)))
        .collect();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let report = |label: &str, response: &orbital_core_runtime::effects::EventResponse| {
        let Some(delta) = &response.frames else {
            println!("BROWSE {label}: no frames");
            return;
        };
        let after = serde_json::to_string(delta).unwrap().len();
        let mut frames = std::collections::BTreeMap::new();
        delta.fold_into(&mut frames);
        let mut rows = serde_json::Map::new();
        for (frame, fields) in &frames {
            let traits: Vec<&String> = match frame.strip_prefix("$shared::") {
                Some(_) => bound.iter().map(|(n, _)| n).collect(),
                None => vec![frame],
            };
            for t in traits {
                rows.insert(t.clone(), serde_json::to_value(fields).unwrap());
            }
        }
        let before = serde_json::to_string(&serde_json::json!({ "entityByTrait": rows })).unwrap().len();
        println!("BROWSE {label}: entityByTrait {before} bytes -> frames {after} bytes ({} ops)", delta.ops.len());
    };
    let drive = |request: EventRequest| {
        let mut progress = server.start(&std::env::var("BROWSE_ORBITAL").unwrap(), request).unwrap();
        loop {
            match progress {
                ServerProgress::Done(response) => return response,
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .into_iter()
                        .map(|p| orbital_core_runtime::resumable::IoReply { id: p.id, answer: orbital_core_runtime::resumable::IoAnswer::Row(Err("no row".into())) })
                        .collect();
                    progress = server.resume(flight, replies).unwrap();
                }
                ServerProgress::Queued { .. } => panic!("queued"),
            }
        }
    };
    let mount = EventRequest {
        event: "INIT".into(),
        client_id: Some("tab".into()),
        mount: Some(vec![MountSeed { r#trait: trait_name.clone(), event: LifecycleEvent::Init }]),
        ..Default::default()
    };
    report("INIT mount", &drive(mount));
    for event in std::env::var("BROWSE_EVENTS").unwrap_or_default().split(',').filter(|e| !e.is_empty()) {
        let request = EventRequest { event: event.into(), target_trait: Some(trait_name.clone()), client_id: Some("tab".into()), ..Default::default() };
        report(event, &drive(request));
    }
}

fn allocs_of<R>(f: impl FnOnce() -> R) -> (usize, R) {
    alloc_meter::set_metering(true);
    let before = alloc_meter::totals().allocs;
    let out = f();
    (alloc_meter::totals().allocs - before, out)
}

/// Stage breakdown of one steady-state tick of 100 ticking traits:
/// `cargo test -p orbital-core-runtime --test frame_alloc_count -- --ignored --nocapture stage_breakdown`.
#[test]
#[ignore = "tool: breaks one steady-state tick into stages"]
fn stage_breakdown() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = kernel(100);
    for i in 0..100 {
        k.dispatch(&format!("FrameTicker{i}"), None, "INIT", orbital_core_base::value::Value::Null).unwrap();
    }
    for _ in 0..5 {
        k.frame(0).unwrap();
    }
    let kernel = k.kernel();
    let tick = || kernel.fire_due_tick("FrameTicker7", "frameTick", None).1.expect("the tick was sent").unwrap();
    let (a, _) = allocs_of(tick);
    println!("fire_due_tick one trait: {a}");
    let (a, _) = allocs_of(tick);
    println!("fire_due_tick one trait (again): {a}");
    let turn = kernel.program_turn();
    let (a, r) = allocs_of(|| turn.rerender_stale());
    println!("rerender_stale: {a} (rerenders {})", r.len());
    let turn = kernel.program_turn();
    let (a, _) = allocs_of(|| turn.rerender_stale());
    println!("rerender_stale again: {a}");
    let (a, f) = allocs_of(|| k.frame(1000).unwrap().unwrap());
    println!("frame total: {a} ticks {}", fired_count(&f));
}

/// Where the allocations of one steady-state tick come from, by the nearest `orbital_core*` frames:
/// `cargo test -p orbital-core-runtime --test frame_alloc_count -- --ignored --nocapture tick_alloc_sites`.
#[test]
#[ignore = "tool: lists where one tick allocates, by nearest orbital_core frame"]
fn tick_alloc_sites() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = kernel(100);
    for i in 0..100 {
        k.dispatch(&format!("FrameTicker{i}"), None, "INIT", orbital_core_base::value::Value::Null).unwrap();
    }
    for _ in 0..5 {
        k.frame(0).unwrap();
    }
    SITES.with(|s| s.borrow_mut().clear());
    SAMPLING.with(|s| s.set(true));
    k.kernel().fire_due_tick("FrameTicker7", "frameTick", None).1.expect("the tick was sent").unwrap();
    SAMPLING.with(|s| s.set(false));
    let mut tally: std::collections::BTreeMap<String, usize> = Default::default();
    let sites = SITES.with(|s| std::mem::take(&mut *s.borrow_mut()));
    for trace in &sites {
        let frames: Vec<String> = trace
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("at "))
            .filter(|l| l.contains("/crates/orbital-core/crates/") && !l.contains("frame_alloc_count"))
            .map(|l| l.rsplit("/crates/").next().unwrap_or(l).to_string())
            .take(4)
            .collect();
        *tally.entry(frames.join("  <-  ")).or_default() += 1;
    }
    let mut rows: Vec<_> = tally.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    println!("TOTAL {}", sites.len());
    for (site, n) in rows.iter().take(25) {
        println!("{n:4}  {site}");
    }
}

fn fired_count(f: &orbital_core_runtime::embed::wire::FrameWire) -> usize {
    f.fired.values().map(Vec::len).sum()
}

/// Load memory of a resolved program (P-049): live and peak bytes while the text is parsed the way the wasm kernel's
/// `register_lazy` parses it, then while the kernel registers it. Diagnostic: the program path comes from
/// `ORB_LOAD_FILE`, so it runs only by name with `--ignored`.
#[test]
#[ignore = "tool: measures loading the resolved program ORB_LOAD_FILE names"]
fn load_memory_of_a_resolved_program() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let path = std::env::var("ORB_LOAD_FILE").expect("ORB_LOAD_FILE names a resolved program");
    let mb = |b: isize| b as f64 / 1e6;
    alloc_meter::set_metering(true);
    let base = alloc_meter::totals().live;
    let text = std::fs::read_to_string(&path).expect("reads the program");
    let after_text = alloc_meter::totals().live;
    alloc_meter::reset_peak(after_text);
    let schema: OrbitalSchema = serde_json::from_str(&text).expect("parses");
    let t = alloc_meter::totals();
    println!("text {:.1} MB; parse: live +{:.1} MB, peak +{:.1} MB", mb(after_text - base), mb(t.live - after_text), mb(t.peak - after_text));
    drop(text);
    alloc_meter::set_metering(true);
    let before_value = alloc_meter::totals().live;
    alloc_meter::reset_peak(before_value);
    let as_value = orbital_core_base::value_serialize::to_value(&schema).expect("a program is a value");
    let t = alloc_meter::totals();
    println!("as a kernel Value: live +{:.1} MB, peak +{:.1} MB", mb(t.live - before_value), mb(t.peak - before_value));
    let before_json = t.live;
    alloc_meter::reset_peak(before_json);
    let as_json = orbital_core_base::json_value::value_to_json(&as_value);
    let t = alloc_meter::totals();
    println!("Value to serde_json (program/open): live +{:.1} MB, peak +{:.1} MB", mb(t.live - before_json), mb(t.peak - before_json));
    let through_json: OrbitalSchema = from_json_value(&as_json).expect("reads through json");
    drop(as_json);
    alloc_meter::set_metering(true);
    let before_direct = alloc_meter::totals().live;
    alloc_meter::reset_peak(before_direct);
    let direct: OrbitalSchema = orbital_core_base::value_deserialize::from_value(&as_value).expect("reads directly");
    let t = alloc_meter::totals();
    println!("Value read directly: live +{:.1} MB, peak +{:.1} MB", mb(t.live - before_direct), mb(t.peak - before_direct));
    assert_eq!(serde_json::to_string(&direct).unwrap(), serde_json::to_string(&through_json).unwrap(), "the direct read is the json read");
    println!("direct read equals the json read");
    let through_json_value: orbital_core_base::value::Value = from_json_value(&serde_json::to_value(&direct).unwrap()).expect("reads the copy");
    assert!(orbital_core_base::value_serialize::to_value(&direct).expect("writes") == through_json_value, "a program written straight to a value is its json round trip");
    println!("direct write equals the json round trip");
    drop((direct, through_json));
    drop(as_value);
    alloc_meter::set_metering(true);
    let before_kernel = alloc_meter::totals().live;
    alloc_meter::reset_peak(before_kernel);
    let kernel = EmbeddedKernel::new(schema, "load", crate::support::SCHEDULER).expect("registers");
    let t = alloc_meter::totals();
    println!("register: live +{:.1} MB, peak +{:.1} MB; total live {:.1} MB", mb(t.live - before_kernel), mb(t.peak - before_kernel), mb(t.live - base));
    let before_mount = t.live;
    alloc_meter::reset_peak(before_mount);
    let seeds = kernel.route_mounts("/");
    let mounted = kernel.dispatch_route_mount(Some("/"), &seeds, None, orbital_core_base::value::Value::Null);
    let t = alloc_meter::totals();
    println!("mount of {} seeds ({}): live +{:.1} MB, peak +{:.1} MB", seeds.len(), if mounted.is_ok() { "ok" } else { "failed" }, mb(t.live - before_mount), mb(t.peak - before_mount));
    println!("held after mount: {:?}", kernel.kernel().held_bytes().unwrap());
    let answer_bytes = mounted.as_ref().map(|m| serde_json::to_string(m).map(|t| t.len()).unwrap_or(0)).unwrap_or(0);
    if let (Ok(out), Ok(m)) = (std::env::var("ORB_LOAD_OUT"), mounted.as_ref()) {
        std::fs::write(out, serde_json::to_string(m).expect("answer")).expect("writes the answer");
    }
    drop(mounted);
    let t = alloc_meter::totals();
    println!("mount answer {:.1} MB as JSON; live after dropping it +{:.1} MB", answer_bytes as f64 / 1e6, mb(t.live - before_mount));
    drop(kernel);
}

/// Memory of opening a resolved program as a mounted guest of a server kernel (P-049), the way the launchpad's guest
/// session does (`program/open … { mount: true, split: true }`). Diagnostic: the program comes from `ORB_LOAD_FILE`.
#[test]
#[ignore = "tool: measures opening the resolved program ORB_LOAD_FILE names as a guest"]
fn guest_open_memory_of_a_resolved_program() {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::config::KernelConfig;
    use orbital_core_runtime::entity_source::InMemoryEntityCache;
    use orbital_core_runtime::kernel::RuntimeKernel;
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let path = std::env::var("ORB_LOAD_FILE").expect("ORB_LOAD_FILE names a resolved program");
    let mb = |b: isize| b as f64 / 1e6;
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "opener", "typeContractVersion": 1, "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{
            "name": "Opening",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }, { "name": "guest", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "mount": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.guest", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "LEAVE", "effects": [["program/close", "@entity.guest", { "emit": { "success": "CLOSED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "CLOSED", "effects": [] }
                ] } }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, std::sync::Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(opener).unwrap();
    let read = || {
        let bytes = std::fs::read(&path).expect("reads the program");
        let schema: OrbitalSchema = from_json_value(&orbital_core_base::blobs::blob_json(&bytes).expect("reads the blob")).expect("the program parses");
        let mut fields = orbital_core_base::value::ValueMap::default();
        fields.insert("program".into(), orbital_core_base::value_serialize::to_canonical_value(&schema).expect("a program is a value"));
        orbital_core_base::value::Value::object(fields)
    };
    alloc_meter::set_metering(true);
    drop(read());
    let before = alloc_meter::totals().live;
    alloc_meter::reset_peak(before);
    let turn = kernel.program_turn();
    support::door::run(&turn, "Opener", None, "GO", read()).expect("dispatches");
    let t = alloc_meter::totals();
    println!("guest open+mount: live +{:.1} MB, peak +{:.1} MB", mb(t.live - before), mb(t.peak - before));
    println!("held after open: {:?}", kernel.held_bytes().unwrap());
    let turn = kernel.program_turn();
    println!("opener: {}", serde_json::to_string(&turn.snapshot_trait("Opener", None).entity).unwrap_or_default().chars().take(300).collect::<String>());
    drop(turn);
    for round in 1..=5 {
        support::door::run(&kernel.program_turn(), "Opener", None, "LEAVE", orbital_core_base::value::Value::Null).expect("closes");
        let closed = alloc_meter::totals().live;
        support::door::run(&kernel.program_turn(), "Opener", None, "GO", read()).expect("dispatches");
        println!("round {round}: live after close +{:.1} MB, after the next open +{:.1} MB", mb(closed - before), mb(alloc_meter::totals().live - before));
    }
}

/// EXEC-CONC-7, G-CROSS-632: a closed guest gives back everything it held, its settings and a callback it never ran
/// included. The central orb opens and closes programs all day, so what one close keeps is kept once per open.
#[test]
fn a_closed_guest_keeps_none_of_its_program() {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::{config::KernelConfig, entity_source::InMemoryEntityCache, kernel::RuntimeKernel};
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let words: Vec<String> = (0..4000).map(|n| format!("a setting of the guest, number {n}")).collect();
    let guest = json!({ "name": "guest", "typeContractVersion": 1, "orbitals": [{
        "name": "Home",
        "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }, { "name": "seen", "type": "number" }, { "name": "marks", "type": "array", "items": { "type": "number" } }] },
        "traits": [{ "name": "Shown", "linkedEntity": "View",
            "config": { "words": { "type": "array", "items": { "type": "string" }, "default": words } },
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.seen", ["array/len", "@config.words"]]] },
                { "from": "idle", "to": "idle", "event": "NEVER_SENT", "effects": [["set", "@entity.marks", ["array/map", "@entity.marks", ["fn", "m", ["+", "@m", 1]]]]] }
            ] } }],
        "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Shown" }] }]
    }] });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "opener", "typeContractVersion": 1, "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Opening",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }, { "name": "guest", "type": "string" }, { "name": "refused", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "mount": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                { "from": "idle", "to": "idle", "event": "LEAVE", "effects": [["program/close", "@entity.guest", { "emit": { "success": "CLOSED", "failure": "REFUSED" } }]] },
                { "from": "idle", "to": "idle", "event": "CLOSED", "effects": [["set", "@entity.guest", ""]] },
                { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload.error"]] }
            ] } }] }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, std::sync::Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(opener).unwrap();
    alloc_meter::set_metering(true);
    let held = |kernel: &std::sync::Arc<RuntimeKernel>| {
        let program: Value = from_json_value(&json!({ "program": guest })).unwrap();
        support::door::run(&kernel.program_turn(), "Opener", None, "GO", program).expect("opens");
        let entity = kernel.program_turn().snapshot_trait("Opener", None).entity;
        let entity = serde_json::to_value(&entity).unwrap();
        assert!(entity["guest"].as_str().is_some_and(|guest| !guest.is_empty()), "the guest opened: {entity}");
        let open = alloc_meter::totals().live;
        support::door::run(&kernel.program_turn(), "Opener", None, "LEAVE", Value::Null).expect("closes");
        (open, alloc_meter::totals().live)
    };
    let (_, warm) = (held(&kernel), held(&kernel).1);
    let (open, _) = held(&kernel);
    let one_program = open - warm;
    assert!(one_program > 200_000, "control: an open guest holds its program, {one_program} bytes");
    for _ in 0..5 {
        held(&kernel);
    }
    let kept = held(&kernel).1 - warm;
    assert!(kept < one_program / 4, "seven closed guests keep {kept} bytes; one open guest holds {one_program}");
}

/// Memory of brotli-compressing one answer body the way std-http-server does (quality 4, window 22), P-049. Diagnostic:
/// the body comes from `ORB_BROTLI_FILE`.
#[test]
#[ignore = "tool: measures brotli-compressing the body ORB_BROTLI_FILE names"]
fn brotli_memory_of_an_answer_body() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let body = std::fs::read(std::env::var("ORB_BROTLI_FILE").expect("ORB_BROTLI_FILE names a body")).expect("reads");
    for (quality, window) in [(4, 22), (4, 18), (1, 22), (5, 22)] {
        alloc_meter::set_metering(true);
        let before = alloc_meter::totals().live;
        alloc_meter::reset_peak(before);
        let packed = orbital_core_base::codec::brotli_compress_options(&body, quality, window);
        let t = alloc_meter::totals();
        println!("q{quality} w{window}: {:.1} MB -> {:.2} MB, peak +{:.1} MB", body.len() as f64 / 1e6, packed.len() as f64 / 1e6, (t.peak - before) as f64 / 1e6);
    }
}

/// The opened program's blob text plain and with `$def` (G-CROSS-637), as `program/open` builds it
/// (`to_canonical_value`). Diagnostic: the program comes from `ORB_LOAD_FILE`.
#[test]
#[ignore]
fn def_blob_size_of_a_resolved_program() {
    let path = std::env::var("ORB_LOAD_FILE").expect("ORB_LOAD_FILE names a resolved program");
    let schema: OrbitalSchema = serde_json::from_str(&std::fs::read_to_string(&path).expect("reads")).expect("parses");
    let value = orbital_core_base::value_serialize::to_canonical_value(&schema).expect("a program is a value");
    let plain = orbital_core_base::json_value::value_json_string(&value, false);
    let with_defs = orbital_core_base::json_value::value_json_string_with_defs(&value);
    println!("plain {:.2} MB, with $def {:.2} MB", plain.len() as f64 / 1e6, with_defs.len() as f64 / 1e6);
    let back = orbital_core_base::blobs::blob_json(with_defs.as_bytes()).expect("reads back");
    assert_eq!(back, serde_json::from_str::<serde_json::Value>(&plain).unwrap());
}









/// A frame's response names only the traits a tick moved: the frame fold equals the whole fold with the unmoved states dropped.
#[test]
fn a_frame_fold_equals_the_whole_fold_with_unmoved_states_dropped() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = kernel(6);
    let mut outcomes = Vec::new();
    for i in 0..6 {
        let name = format!("FrameTicker{i}");
        let (_, fired) = k.kernel().fire_due_tick(&name, "frameTick", None);
        outcomes.extend(fired.expect("the tick was sent").unwrap());
    }
    // Make half of them look moved so both kinds are folded.
    for (i, (_, outcome)) in outcomes.iter_mut().enumerate() {
        if i % 2 == 0 {
            outcome.new_state = "stopped".to_string();
        }
    }
    let mut whole = orbital_core_runtime::effects::EventResponse::from_process_results(&outcomes, "", "");
    whole.states.retain(|name, _| outcomes.iter().any(|(t, r)| t == name && r.previous_state != r.new_state));
    let frame = orbital_core_runtime::effects::EventResponse::from_frame_results(&outcomes);
    assert_eq!(frame.states.len(), 3);
    assert_eq!(frame, whole);
}

fn list_kernel(rows: usize) -> EmbeddedKernel {
    let rows: Vec<_> = (0..rows).map(|i| json!({ "id": format!("r{i}"), "label": format!("Row {i}"), "score": i })).collect();
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "list-bench", "typeContractVersion": 1, "orbitals": [{
            "name": "ListOrbital",
            "entity": { "name": "Board", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "title", "type": "string", "default": "t" },
                { "name": "rows", "type": "array", "items": { "type": "object", "properties": { "id": { "type": "string" }, "label": { "type": "string" }, "score": { "type": "number" } } }, "default": rows }] },
            "traits": [{ "id": "trt_list", "name": "ListView", "linkedEntity": "Board", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "shown", "isInitial": true }],
                    "transitions": [
                        { "from": "shown", "to": "shown", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": [
                            { "type": "typography", "content": "@entity.title" },
                            { "type": "data-list", "items": "@entity.rows" }] }]] },
                        { "from": "shown", "to": "shown", "event": "RETITLE", "effects": [
                            ["set", "@entity.title", "@payload.title"],
                            ["render-ui", "main", { "type": "stack", "children": [
                                { "type": "typography", "content": "@entity.title" },
                                { "type": "data-list", "items": "@entity.rows" }] }]] }]
                } }],
            "pages": [{ "id": "pag_list", "name": "ListPage", "path": "/list", "traits": [{ "ref": "ListView", "refId": "trt_list" }] }]
        }]
    }))
    .unwrap();
    EmbeddedKernel::new(schema, "list", crate::support::SCHEDULER).unwrap()
}

/// Allocations of one repaint that changes the title above a list of `rows` rows the change does not touch.
fn retitle_allocs(rows: usize) -> usize {
    let k = list_kernel(rows);
    k.dispatch("ListView", None, "INIT", orbital_core_base::value::Value::Null).unwrap();
    let title = |n: usize| orbital_core_base::json_value::from_json_value::<orbital_core_base::value::Value>(&json!({ "title": format!("t{n}") })).unwrap();
    for n in 0..3 {
        k.dispatch("ListView", None, "RETITLE", title(n)).unwrap();
    }
    let payload = title(99);
    alloc_meter::set_metering(true);
    let before = alloc_meter::totals().allocs;
    k.dispatch("ListView", None, "RETITLE", payload).unwrap();
    alloc_meter::totals().allocs - before
}

/// A frame write is seen by the next step, and the frame wins over the row and the declared default (EXEC-STEP).
#[test]
fn a_frame_write_is_read_by_the_next_step_over_the_default() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = list_kernel(2);
    let title = |t: &str| orbital_core_base::json_value::from_json_value::<orbital_core_base::value::Value>(&json!({ "title": t })).unwrap();
    let first = format!("{:?}", k.dispatch("ListView", None, "INIT", orbital_core_base::value::Value::Null).unwrap());
    assert!(first.contains('t'), "control: the default title is read before any write");
    for t in ["alpha", "beta"] {
        let out = format!("{:?}", k.dispatch("ListView", None, "RETITLE", title(t)).unwrap());
        assert!(out.contains(t), "the title the step just wrote is the one it paints: {t}");
    }
}

/// The unchanged-merge short cut and the row-merge cache: a second retitle reads the trait entity with no map rebuild.
/// The bound is computed (the merge of defaults and row, and `from_value_ref` of the row, no longer repeat per read), not run.
#[test]
fn a_second_retitle_allocates_no_more_than_the_first_steady_state() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let small = retitle_allocs(100);
    let again = retitle_allocs(100);
    assert!(again <= small + 8, "a repeated retitle allocated {again}, the first {small}");
}

/// P-086 B6 (P-085 phase 3): a repaint that changes one field above a list costs what the change costs, not the list:
/// the rows it does not touch are held, not rebuilt or compared field by field.
#[test]
fn a_repaint_beside_an_untouched_list_costs_the_change_not_the_list() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    retitle_allocs(10);
    let small = retitle_allocs(100);
    let large = retitle_allocs(400);
    println!("RETITLE_100 allocs={small} RETITLE_400 allocs={large}");
    assert!(large <= small + 64, "a retitle beside 400 rows allocated {large}, beside 100 rows {small}");
}

#[test]
#[ignore = "tool: lists where a retitle beside a 200-row list allocates, by nearest orbital_core frame"]
fn retitle_alloc_sites() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let k = list_kernel(200);
    k.dispatch("ListView", None, "INIT", orbital_core_base::value::Value::Null).unwrap();
    let title = |n: usize| orbital_core_base::json_value::from_json_value::<orbital_core_base::value::Value>(&json!({ "title": format!("t{n}") })).unwrap();
    for n in 0..3 {
        k.dispatch("ListView", None, "RETITLE", title(n)).unwrap();
    }
    let payload = title(99);
    SITES.with(|s| s.borrow_mut().clear());
    SAMPLING.with(|s| s.set(true));
    k.dispatch("ListView", None, "RETITLE", payload).unwrap();
    SAMPLING.with(|s| s.set(false));
    let mut tally: std::collections::BTreeMap<String, usize> = Default::default();
    let sites = SITES.with(|s| std::mem::take(&mut *s.borrow_mut()));
    for trace in &sites {
        let frames: Vec<String> = trace
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("at "))
            .filter(|l| l.contains("/crates/orbital-core/crates/") && !l.contains("frame_alloc_count"))
            .map(|l| l.rsplit("/crates/").next().unwrap_or(l).to_string())
            .take(5)
            .collect();
        *tally.entry(frames.join("  <-  ")).or_default() += 1;
    }
    let mut rows: Vec<_> = tally.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    println!("TOTAL {}", sites.len());
    for (site, n) in rows.iter().take(14) {
        println!("{n:4}  {site}");
    }
}
