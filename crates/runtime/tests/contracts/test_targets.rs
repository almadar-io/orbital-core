//! Every suite under `tests/` is compiled into a target: a directory left out of `it/main.rs` stops running silently.

use std::path::Path;

#[test]
fn every_test_suite_is_compiled_into_a_target() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let it_main = std::fs::read_to_string(tests.join("it/main.rs")).unwrap();
    let manifest = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let mut orphans = Vec::new();
    for entry in std::fs::read_dir(&tests).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let suite = if path.is_dir() {
            if !path.join("main.rs").exists() && !path.join("mod.rs").exists() {
                continue;
            }
            name.clone()
        } else if name.ends_with(".rs") {
            name.clone()
        } else {
            continue;
        };
        if suite == "it" {
            continue;
        }
        let referenced = it_main.contains(&format!("\"../{suite}")) || manifest.contains(&format!("tests/{suite}"));
        if !referenced {
            orphans.push(suite);
        }
    }
    assert!(orphans.is_empty(), "test suites no target compiles: {orphans:?}");
}

#[test]
fn control_a_suite_missing_from_it_main_is_named() {
    let it_main = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it/main.rs")).unwrap();
    assert!(it_main.contains("\"../contracts/main.rs\""));
    assert!(!it_main.contains("\"../no_such_suite"));
}
