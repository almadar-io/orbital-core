//! G-ORBITAL-CORE-311: `SystemTime::now()` and `Instant::now()` trap on wasm32, so wasm-reachable kernel code reads
//! time through `time_util`. A new direct read in the base, eval or runtime sources fails here.

use std::fs;
use std::path::{Path, PathBuf};

const DIRECT_READS: [&str; 2] = ["SystemTime::now", "Instant::now"];

/// Blocking condvar waits, scheduler threads and native-only credentials: none runs on wasm32, where a host has one thread.
const NATIVE_THREADED: [&str; 8] = [
    "/kernel/deadlines.rs",
    "/kernel/call.rs",
    "/kernel/inbound.rs",
    "/kernel/owners/store_call_tests.rs",
    "/kernel/scheduler/",
    "/kernel/resumable/answer.rs",
    "/security/credentials.rs",
    "/kernel/dispatch_run/entry.rs",
];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("base sits under crates/").to_path_buf()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("source dir reads") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn exempt(rel: &str) -> bool {
    rel.ends_with("util/time_util.rs")
        || rel.ends_with("util/logging.rs")
        || rel.contains("/host/os_host/")
        || NATIVE_THREADED.iter().any(|part| rel.contains(part))
        || rel.ends_with("/tests.rs")
        || rel.contains("/tests/")
        || rel.contains("/runtime/src/step_tests/")
}

fn offending_lines(source: &str) -> Vec<(usize, String)> {
    let test_gate = |line: &str| {
        let line = line.trim_start();
        line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test,")
    };
    source
        .lines()
        .take_while(|line| !test_gate(line))
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//") && !line.contains("web_time::") && DIRECT_READS.iter().any(|read| line.contains(read)))
        .map(|(n, line)| (n + 1, line.trim().to_string()))
        .collect()
}

#[test]
fn no_wasm_reachable_source_reads_the_os_clock_directly() {
    let mut files = Vec::new();
    for krate in ["base", "eval", "runtime"] {
        rust_files(&crates_dir().join(krate).join("src"), &mut files);
    }
    let mut found = Vec::new();
    for file in files {
        let rel = file.to_string_lossy().replace('\\', "/");
        if exempt(&rel) {
            continue;
        }
        let source = fs::read_to_string(&file).expect("source reads");
        for (n, line) in offending_lines(&source) {
            found.push(format!("{rel}:{n}: {line}"));
        }
    }
    assert!(found.is_empty(), "read time through orbital_core_base::time_util::now_millis:\n{}", found.join("\n"));
}

#[test]
fn control_the_scan_flags_a_direct_read_and_skips_test_modules() {
    let live = "fn f() { let _ = std::time::SystemTime::now(); }";
    assert_eq!(offending_lines(live).len(), 1);
    let in_tests = "fn f() {}\n#[cfg(test)]\nmod t { fn g() { let _ = std::time::Instant::now(); } }";
    assert!(offending_lines(in_tests).is_empty());
    let in_gated_tests = "fn f() {}\n#[cfg(all(test, feature = \"std\"))]\nmod t { fn g() { let _ = std::time::Instant::now(); } }";
    assert!(offending_lines(in_gated_tests).is_empty());
}

#[test]
fn the_routed_clock_reads_a_current_instant() {
    use orbital_core_base::time_util::{now_millis, now_rfc3339};
    let ms = now_millis();
    assert!(ms > 1_700_000_000_000, "{ms}");
    let stamp = chrono::DateTime::parse_from_rfc3339(&now_rfc3339()).expect("an RFC3339 stamp").timestamp_millis();
    assert!((stamp - ms).abs() < 60_000, "{stamp} vs {ms}");
}
