use crate::json_value::from_json_str;
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "orbital-core-behavior-packages-test-{}-{}-{}",
            std::process::id(),
            n,
            tag
        ));
        fs::create_dir_all(&dir).unwrap();
        TestTempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A core that provides language `language` and nothing else: discovery reads only its language version.
fn fake_core(node_modules: &Path, language: &str) {
    let dir = node_modules.join("@almadar/core");
    fs::create_dir_all(&dir).unwrap();
    let pkg_json = serde_json::json!({
        "name": "@almadar/core",
        "version": "10.1.0",
        "orbLanguage": { "version": language }
    });
    fs::write(dir.join("package.json"), pkg_json.to_string()).unwrap();
}

fn fake_package(node_modules: &Path, name: &str, prefix: &str, version: &str) -> PathBuf {
    if !node_modules.join("@almadar/core").exists() {
        fake_core(node_modules, "1.9.0");
    }
    let pkg_dir = node_modules.join(name);
    fs::create_dir_all(&pkg_dir).unwrap();
    let registry_dir = pkg_dir.join("behaviors/registry");
    fs::create_dir_all(&registry_dir).unwrap();
    fs::write(registry_dir.join(format!("{prefix}-x.orb")), "{}").unwrap();
    fs::create_dir_all(pkg_dir.join("dist")).unwrap();
    fs::write(pkg_dir.join("dist/vectors.vec"), "x").unwrap();

    let pkg_json = serde_json::json!({
        "name": name,
        "version": version,
        "orb": {
            "prefix": prefix,
            "registry": "behaviors/registry",
            "vectors": "dist/vectors.vec",
            "language": "^1.9"
        },
        "peerDependencies": { "@almadar/std": ">=1.0.0" }
    });
    fs::write(
        pkg_dir.join("package.json"),
        serde_json::to_string_pretty(&pkg_json).unwrap(),
    )
    .unwrap();
    pkg_dir
}

/// `fake_package`, but with an explicit `dependencies`/`peerDependencies`
/// `@almadar/core` range (either may be `None`) — for `core_range`
/// precedence tests.
fn fake_package_with_core(
    node_modules: &Path,
    name: &str,
    prefix: &str,
    version: &str,
    core_dependency: Option<&str>,
    core_peer_dependency: Option<&str>,
) -> PathBuf {
    let pkg_dir = fake_package(node_modules, name, prefix, version);
    let raw = fs::read_to_string(pkg_dir.join("package.json")).unwrap();
    let mut pkg_json: Value = from_json_str(&raw).unwrap();
    let obj = pkg_json.as_object_mut().unwrap();
    if let Some(range) = core_dependency {
        obj.insert(
            "dependencies".to_string(),
            serde_json::json!({ "@almadar/core": range }),
        );
    }
    if let Some(range) = core_peer_dependency {
        obj.insert(
            "peerDependencies".to_string(),
            serde_json::json!({ "@almadar/std": ">=1.0.0", "@almadar/core": range }),
        );
    }
    fs::write(
        pkg_dir.join("package.json"),
        serde_json::to_string_pretty(&pkg_json).unwrap(),
    )
    .unwrap();
    pkg_dir
}

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn write_lock(pkg_dir: &Path, files: Value) {
    let lock = serde_json::json!({ "version": 1, "files": files });
    fs::write(
        pkg_dir.join("sidecars.lock.json"),
        serde_json::to_string(&lock).unwrap(),
    )
    .unwrap();
}

fn lock_entry(bytes: u64) -> Value {
    serde_json::json!({
        "sha256": SHA,
        "bytes": bytes,
        "url": "https://storage.example.test/o/x?token=SECRET"
    })
}

#[test]
fn locked_vectors_absent_from_package_pass_and_resolve_to_cache() {
    let tmp = TestTempDir::new("lock-absent");
    let nm = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
    fs::remove_file(pkg_dir.join("dist/vectors.vec")).unwrap();
    write_lock(
        &pkg_dir,
        serde_json::json!({ "dist/vectors.vec": lock_entry(7) }),
    );
    let cache = tmp.path().join("cache");
    let found = discover_with_cache(tmp.path(), &tmp.path().join("store"), &cache).unwrap();
    let pkg = &found[0];
    assert_eq!(pkg.vectors, Some(cache.join(SHA)));
    assert_eq!(pkg.sidecars.len(), 1);
    assert_eq!(pkg.sidecars[0].rel_path, "dist/vectors.vec");
    assert_eq!(pkg.sidecars[0].sha256, SHA);
    assert_eq!(pkg.sidecars[0].bytes, 7);
    assert_eq!(pkg.sidecars[0].cache_path, cache.join(SHA));
    assert!(
        !cache.exists(),
        "discovery must never create or fill the cache"
    );
}

#[test]
fn lock_entry_wins_even_when_the_package_also_has_the_file() {
    let tmp = TestTempDir::new("lock-wins");
    let nm = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
    write_lock(
        &pkg_dir,
        serde_json::json!({ "dist/vectors.vec": lock_entry(7) }),
    );
    let cache = tmp.path().join("cache");
    let found = discover_with_cache(tmp.path(), &tmp.path().join("store"), &cache).unwrap();
    assert_eq!(found[0].vectors, Some(cache.join(SHA)));
}

#[test]
fn missing_vectors_without_a_lock_entry_still_fails() {
    let tmp = TestTempDir::new("no-lock-missing");
    let nm = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
    fs::remove_file(pkg_dir.join("dist/vectors.vec")).unwrap();
    let err = discover_with_cache(tmp.path(), &tmp.path().join("store"), &tmp.path().join("c"))
        .unwrap_err();
    assert!(
        matches!(
            err,
            DiscoverError::MissingDeclaredPath {
                field: "vectors",
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn a_lock_that_does_not_cover_the_missing_path_still_fails() {
    let tmp = TestTempDir::new("lock-other-path");
    let nm = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
    fs::remove_file(pkg_dir.join("dist/vectors.vec")).unwrap();
    write_lock(
        &pkg_dir,
        serde_json::json!({ "dist/other.json": lock_entry(1) }),
    );
    let err = discover_with_cache(tmp.path(), &tmp.path().join("store"), &tmp.path().join("c"))
        .unwrap_err();
    assert!(
        matches!(
            err,
            DiscoverError::MissingDeclaredPath {
                field: "vectors",
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn an_old_manifest_with_embeddings_loads_with_no_snapshot() {
    let tmp = TestTempDir::new("old-embeddings");
    let nm = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
    let json = fs::read_to_string(pkg_dir.join("package.json"))
        .unwrap()
        .replace(
            r#""vectors": "dist/vectors.vec""#,
            r#""embeddings": ["dist/gone.json", 3]"#,
        );
    fs::write(pkg_dir.join("package.json"), json).unwrap();
    let found =
        discover_with_cache(tmp.path(), &tmp.path().join("store"), &tmp.path().join("c"))
            .unwrap();
    assert_eq!(found[0].vectors, None);
}

#[test]
fn a_manifest_with_neither_key_loads_and_a_non_string_vectors_is_refused() {
    let tmp = TestTempDir::new("neither");
    let nm = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
    let json = fs::read_to_string(pkg_dir.join("package.json")).unwrap();
    let without = json.replace(r#""vectors": "dist/vectors.vec","#, "");
    fs::write(pkg_dir.join("package.json"), without).unwrap();
    let cache = tmp.path().join("c");
    let found = discover_with_cache(tmp.path(), &tmp.path().join("store"), &cache).unwrap();
    assert_eq!(found[0].vectors, None);
    let bad = json.replace(
        r#""vectors": "dist/vectors.vec""#,
        r#""vectors": ["dist/vectors.vec"]"#,
    );
    fs::write(pkg_dir.join("package.json"), bad).unwrap();
    let err = discover_with_cache(tmp.path(), &tmp.path().join("store"), &cache).unwrap_err();
    assert!(
        matches!(err, DiscoverError::InvalidPackageJson { .. }),
        "{err}"
    );
}

#[test]
fn malformed_locks_fail_discovery() {
    let bad: Vec<(&str, String)> = vec![
        ("not json", "{".to_string()),
        ("wrong version", r#"{"version":2,"files":{}}"#.to_string()),
        ("no files", r#"{"version":1}"#.to_string()),
        (
            "short sha",
            r#"{"version":1,"files":{"a":{"sha256":"abc","bytes":1,"url":"https://h.test/x"}}}"#
                .to_string(),
        ),
        (
            "uppercase sha",
            format!(
                r#"{{"version":1,"files":{{"a":{{"sha256":"{}","bytes":1,"url":"https://h.test/x"}}}}}}"#,
                SHA.to_uppercase()
            ),
        ),
        (
            "negative bytes",
            format!(
                r#"{{"version":1,"files":{{"a":{{"sha256":"{SHA}","bytes":-1,"url":"https://h.test/x"}}}}}}"#
            ),
        ),
        (
            "missing url",
            format!(r#"{{"version":1,"files":{{"a":{{"sha256":"{SHA}","bytes":1}}}}}}"#),
        ),
        (
            "relative url",
            format!(
                r#"{{"version":1,"files":{{"a":{{"sha256":"{SHA}","bytes":1,"url":"/x"}}}}}}"#
            ),
        ),
    ];
    for (label, body) in bad {
        let tmp = TestTempDir::new("lock-bad");
        let nm = tmp.path().join("node_modules");
        let pkg_dir = fake_package(&nm, "pkg-a", "pa", "1.0.0");
        fs::write(pkg_dir.join("sidecars.lock.json"), body).unwrap();
        let err =
            discover_with_cache(tmp.path(), &tmp.path().join("store"), &tmp.path().join("c"))
                .unwrap_err();
        assert!(
            matches!(err, DiscoverError::InvalidSidecarLock { .. }),
            "{label}: {err}"
        );
    }
}

#[test]
fn package_without_a_lock_has_no_sidecars() {
    let tmp = TestTempDir::new("no-lock");
    let nm = tmp.path().join("node_modules");
    fake_package(&nm, "pkg-a", "pa", "1.0.0");
    let found =
        discover_with_cache(tmp.path(), &tmp.path().join("store"), &tmp.path().join("c"))
            .unwrap();
    assert!(found[0].sidecars.is_empty());
}

#[test]
fn single_package_all_fields_populated() {
    let tmp = TestTempDir::new("single");
    let node_modules = tmp.path().join("node_modules");
    fake_package(
        &node_modules,
        "@almadar-io/behaviors",
        "almadar-behaviors",
        "0.16.171",
    );
    // Give it a manifest above so the walk does not fall through to a user store.
    fs::write(tmp.path().join("package.json"), "{}").unwrap();

    let user_store = tmp.path().join("unused-user-store");
    let packages = discover(tmp.path(), &user_store).unwrap();

    assert_eq!(packages.len(), 1);
    let pkg = &packages[0];
    assert_eq!(pkg.name, "@almadar-io/behaviors");
    assert_eq!(pkg.version, "0.16.171");
    assert_eq!(pkg.prefix, "almadar-behaviors");
    assert_eq!(pkg.language_range, "^1.9");
    assert_eq!(pkg.std_peer_range.as_deref(), Some(">=1.0.0"));
    assert_eq!(pkg.core_range, None);
    assert!(!pkg.is_link);
    assert!(pkg.vectors.as_ref().unwrap().starts_with(&pkg.root));
    assert_eq!(
        pkg.root,
        fs::canonicalize(node_modules.join("@almadar-io/behaviors")).unwrap()
    );
    assert!(pkg.registry.root().exists());
    assert_eq!(pkg.lolo_source, None);
}

#[test]
fn nested_package_at_grandparent() {
    let tmp = TestTempDir::new("nested");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let grandparent = tmp.path();
    let parent = grandparent.join("parent");
    let start = parent.join("child");
    fs::create_dir_all(&start).unwrap();

    fake_package(
        &grandparent.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );

    let packages = discover(&start, &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].name, "pkg-a");
}

#[test]
fn nearest_wins_over_farther_duplicate() {
    let tmp = TestTempDir::new("nearest-wins");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let far_node_modules = tmp.path().join("node_modules");
    let near_dir = tmp.path().join("near");
    let near_node_modules = near_dir.join("node_modules");
    fs::create_dir_all(&near_node_modules).unwrap();

    fake_package(&far_node_modules, "pkg-a", "pkg-a-prefix", "1.0.0");
    fake_package(&near_node_modules, "pkg-a", "pkg-a-prefix", "2.0.0");

    let packages = discover(&near_dir, &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].version, "2.0.0");
    assert_eq!(
        packages[0].root,
        fs::canonicalize(near_node_modules.join("pkg-a")).unwrap()
    );
}

fn live_package(node_modules: &Path, name: &str, prefix: &str, files: &[&str]) -> PathBuf {
    let pkg_dir = fake_package(node_modules, name, prefix, "1.0.0");
    let lolo = pkg_dir.join("behaviors/lolo");
    for file in files {
        let path = lolo.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
    let raw = fs::read_to_string(pkg_dir.join("package.json")).unwrap();
    let mut pkg_json: Value = from_json_str(&raw).unwrap();
    let orb = pkg_json["orb"].as_object_mut().unwrap();
    orb.remove("registry");
    orb.insert("source".to_string(), Value::String("behaviors/lolo".to_string()));
    fs::write(pkg_dir.join("package.json"), serde_json::to_string_pretty(&pkg_json).unwrap()).unwrap();
    pkg_dir
}

fn discover_in(tmp: &TestTempDir) -> Result<Vec<BehaviorPackage>, DiscoverError> {
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    discover(tmp.path(), &tmp.path().join("unused-user-store"))
}

#[test]
fn unique_behavior_names_in_a_package_pass() {
    let tmp = TestTempDir::new("unique-names");
    live_package(&tmp.path().join("node_modules"), "pkg-a", "pkg-a", &["infra/atoms/std-a.lolo", "ui/atoms/std-b.lolo"]);
    assert_eq!(discover_in(&tmp).unwrap().len(), 1);
}

#[test]
fn same_behavior_name_twice_in_one_package_is_refused_naming_both_files() {
    let tmp = TestTempDir::new("dup-names");
    live_package(
        &tmp.path().join("node_modules"),
        "pkg-a",
        "pkg-a",
        &["infra/atoms/std-calendar.lolo", "ui/core/atoms/std-calendar.lolo"],
    );
    match discover_in(&tmp).unwrap_err() {
        DiscoverError::DuplicateBehaviorName { name, path_a, path_b } => {
            assert_eq!(name, "std-calendar");
            let both = format!("{path_a:?}{path_b:?}");
            assert!(both.contains("infra/atoms/std-calendar.lolo"), "{both}");
            assert!(both.contains("ui/core/atoms/std-calendar.lolo"), "{both}");
        }
        other => panic!("expected DuplicateBehaviorName, got {other:?}"),
    }
}

#[test]
fn same_behavior_name_in_two_different_packages_is_not_a_discovery_error() {
    let tmp = TestTempDir::new("cross-package-names");
    let node_modules = tmp.path().join("node_modules");
    live_package(&node_modules, "pkg-a", "pkg-a", &["atoms/std-shared.lolo"]);
    live_package(&node_modules, "pkg-b", "pkg-b", &["atoms/std-shared.lolo"]);
    assert_eq!(discover_in(&tmp).unwrap().len(), 2);
}

#[test]
fn prefix_conflict_between_two_names() {
    let tmp = TestTempDir::new("prefix-conflict");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let node_modules = tmp.path().join("node_modules");
    fake_package(&node_modules, "pkg-a", "shared-prefix", "1.0.0");
    fake_package(&node_modules, "pkg-b", "shared-prefix", "1.0.0");

    let err = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap_err();
    match err {
        DiscoverError::PrefixConflict {
            prefix,
            package_a,
            package_b,
            ..
        } => {
            assert_eq!(prefix, "shared-prefix");
            let mut names = [package_a, package_b];
            names.sort();
            assert_eq!(names, ["pkg-a".to_string(), "pkg-b".to_string()]);
        }
        other => panic!("expected PrefixConflict, got {other:?}"),
    }
}

#[test]
fn missing_declared_path_names_the_field() {
    let tmp = TestTempDir::new("missing-path");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let node_modules = tmp.path().join("node_modules");
    let pkg_dir = fake_package(&node_modules, "pkg-a", "pkg-a-prefix", "1.0.0");
    fs::remove_dir_all(pkg_dir.join("behaviors/registry")).unwrap();

    let err = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap_err();
    match err {
        DiscoverError::MissingDeclaredPath { package, field, .. } => {
            assert_eq!(package, "pkg-a");
            assert_eq!(field, "registry");
        }
        other => panic!("expected MissingDeclaredPath, got {other:?}"),
    }
}

#[test]
fn user_store_fallback_when_no_manifest_above() {
    let tmp = TestTempDir::new("user-store");
    // No package.json anywhere under tmp.
    let start = tmp.path().join("start");
    fs::create_dir_all(&start).unwrap();

    let user_store = tmp.path().join("user-store-root");
    fake_package(
        &user_store.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );

    let packages = discover(&start, &user_store).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].name, "pkg-a");
}

/// The user store is the final rung unconditionally now — a project dir
/// WITH its own `package.json` (but no ancestor `node_modules` copy of
/// the package) still resolves it from the user store.
#[test]
fn user_store_found_from_project_with_its_own_manifest() {
    let tmp = TestTempDir::new("user-store-still-consulted");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let start = tmp.path().join("start");
    fs::create_dir_all(&start).unwrap();

    let user_store = tmp.path().join("user-store-root");
    fake_package(
        &user_store.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );

    let packages = discover(&start, &user_store).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].name, "pkg-a");
    assert_eq!(
        packages[0].root,
        fs::canonicalize(user_store.join("node_modules/pkg-a")).unwrap()
    );
}

/// A project's own copy of a package shadows the user-store install of
/// the same name — nearest-wins dedupe, user store as the lowest rung.
#[test]
fn project_copy_shadows_user_store_copy_of_same_name() {
    let tmp = TestTempDir::new("project-shadows-user-store");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let project_node_modules = tmp.path().join("node_modules");
    fake_package(&project_node_modules, "pkg-a", "pkg-a-prefix", "2.0.0");

    let user_store = tmp.path().join("user-store-root");
    fake_package(
        &user_store.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );

    let packages = discover(tmp.path(), &user_store).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].version, "2.0.0");
    assert_eq!(
        packages[0].root,
        fs::canonicalize(project_node_modules.join("pkg-a")).unwrap()
    );
}

/// The prefix-conflict check runs over the union of ancestor + user-store
/// packages, not just the ancestor walk.
#[test]
fn prefix_conflict_between_project_package_and_user_store_package() {
    let tmp = TestTempDir::new("prefix-conflict-project-vs-user-store");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    fake_package(
        &tmp.path().join("node_modules"),
        "pkg-a",
        "shared-prefix",
        "1.0.0",
    );

    let user_store = tmp.path().join("user-store-root");
    fake_package(
        &user_store.join("node_modules"),
        "pkg-b",
        "shared-prefix",
        "1.0.0",
    );

    let err = discover(tmp.path(), &user_store).unwrap_err();
    match err {
        DiscoverError::PrefixConflict {
            prefix,
            package_a,
            package_b,
            ..
        } => {
            assert_eq!(prefix, "shared-prefix");
            let mut names = [package_a, package_b];
            names.sort();
            assert_eq!(names, ["pkg-a".to_string(), "pkg-b".to_string()]);
        }
        other => panic!("expected PrefixConflict, got {other:?}"),
    }
}

#[test]
fn core_range_parsed_from_dependencies() {
    let tmp = TestTempDir::new("core-range-deps");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let node_modules = tmp.path().join("node_modules");
    fake_package_with_core(
        &node_modules,
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
        Some("^10.99.0"),
        None,
    );

    let packages = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].core_range.as_deref(), Some("^10.99.0"));
}

#[test]
fn core_range_peer_dependency_wins_over_dependency() {
    let tmp = TestTempDir::new("core-range-peer-wins");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let node_modules = tmp.path().join("node_modules");
    fake_package_with_core(
        &node_modules,
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
        Some("^9.0.0"),
        Some("^10.99.0"),
    );

    let packages = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].core_range.as_deref(), Some("^10.99.0"));
}

#[test]
#[cfg(unix)]
fn symlinked_entry_reports_is_link_and_realpath() {
    use std::os::unix::fs::symlink;

    let tmp = TestTempDir::new("symlink");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let real_root = tmp.path().join("real-packages");
    fs::create_dir_all(&real_root).unwrap();
    let real_pkg_dir = fake_package(&real_root, "pkg-a", "pkg-a-prefix", "1.0.0");

    let node_modules = tmp.path().join("node_modules");
    fs::create_dir_all(&node_modules).unwrap();
    fake_core(&node_modules, "1.9.0");
    symlink(&real_pkg_dir, node_modules.join("pkg-a")).unwrap();

    let packages = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
    assert!(packages[0].is_link);
    assert_eq!(packages[0].root, fs::canonicalize(&real_pkg_dir).unwrap());
}

#[test]
fn language_and_peer_semver_checks() {
    assert!(language_satisfies(">=4.10.0", "4.10.0").unwrap());
    assert!(!language_satisfies(">=4.10.0", "4.9.9").unwrap());
    assert!(!language_satisfies("^4.10", "5.0.0").unwrap());
    assert!(std_peer_satisfies(">=16.0.0", "16.223.0").unwrap());
    assert!(core_satisfies("^10.99.0", "10.99.1").unwrap());
    assert!(!core_satisfies("^10.99.0", "11.0.0").unwrap());
}

#[test]
fn package_json_without_orb_block_is_ignored() {
    let tmp = TestTempDir::new("no-orb");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let node_modules = tmp.path().join("node_modules");
    let pkg_dir = node_modules.join("plain-pkg");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::write(
        pkg_dir.join("package.json"),
        serde_json::json!({ "name": "plain-pkg", "version": "1.0.0" }).to_string(),
    )
    .unwrap();

    let packages = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap();
    assert!(packages.is_empty());
}

#[test]
fn scoped_package_is_found() {
    let tmp = TestTempDir::new("scoped");
    fs::write(tmp.path().join("package.json"), "{}").unwrap();
    let node_modules = tmp.path().join("node_modules");
    fake_package(&node_modules, "@scope/name", "scope-prefix", "1.0.0");

    let packages = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].name, "@scope/name");
    assert_eq!(packages[0].prefix, "scope-prefix");
}

#[test]
fn not_installed_message_names_the_package_and_install_command() {
    assert_eq!(
        not_installed_message(STD_PACKAGE),
        "@almadar/std is not installed — run `orb update` (or with `--global`)"
    );
    assert_eq!(
        not_installed_message("@fake-io/behaviors"),
        "@fake-io/behaviors is not installed — run `orb add @fake-io/behaviors` (or with `--global`)"
    );
    assert_eq!(
        install_command(crate::language_data::CORE_PACKAGE),
        "orb update",
        "core is what orb installs itself"
    );
}

/// A plain npm package.json (no `orb` block) — `find_npm_package` targets
/// ordinary npm packages like verify engines, not behavior packages.
fn fake_npm_package(
    node_modules: &Path,
    name: &str,
    version: &str,
    bin: Option<Value>,
) -> PathBuf {
    let pkg_dir = node_modules.join(name);
    fs::create_dir_all(&pkg_dir).unwrap();
    let mut pkg_json = serde_json::json!({ "name": name, "version": version });
    if let Some(bin_value) = bin {
        pkg_json
            .as_object_mut()
            .unwrap()
            .insert("bin".to_string(), bin_value);
    }
    fs::write(
        pkg_dir.join("package.json"),
        serde_json::to_string_pretty(&pkg_json).unwrap(),
    )
    .unwrap();
    pkg_dir
}

#[test]
fn find_npm_package_nearest_wins_over_farther_duplicate() {
    let tmp = TestTempDir::new("npm-nearest-wins");
    let far_node_modules = tmp.path().join("node_modules");
    let near_dir = tmp.path().join("b");
    let near_node_modules = near_dir.join("node_modules");
    fs::create_dir_all(&near_node_modules).unwrap();
    let start = near_dir.join("c");
    fs::create_dir_all(&start).unwrap();

    fake_npm_package(&far_node_modules, "verify-tool", "1.0.0", None);
    fake_npm_package(&near_node_modules, "verify-tool", "2.0.0", None);

    let user_store = tmp.path().join("unused-user-store");
    let pkg = find_npm_package("verify-tool", &start, &user_store).unwrap();
    assert_eq!(pkg.version, "2.0.0");
    assert_eq!(
        pkg.root,
        fs::canonicalize(near_node_modules.join("verify-tool")).unwrap()
    );
}

#[test]
fn find_npm_package_user_store_is_last_rung() {
    let tmp = TestTempDir::new("npm-user-store-last");
    let start = tmp.path().join("start");
    fs::create_dir_all(&start).unwrap();
    let user_store = tmp.path().join("user-store-root");
    fake_npm_package(
        &user_store.join("node_modules"),
        "verify-tool",
        "1.0.0",
        None,
    );

    let pkg = find_npm_package("verify-tool", &start, &user_store).unwrap();
    assert_eq!(pkg.version, "1.0.0");

    // A project copy of the same name shadows the user-store copy.
    let project_node_modules = tmp.path().join("node_modules");
    fake_npm_package(&project_node_modules, "verify-tool", "2.0.0", None);
    let pkg = find_npm_package("verify-tool", &start, &user_store).unwrap();
    assert_eq!(pkg.version, "2.0.0");
    assert_eq!(
        pkg.root,
        fs::canonicalize(project_node_modules.join("verify-tool")).unwrap()
    );
}

#[test]
fn find_npm_package_string_bin_keys_by_unscoped_name() {
    let tmp = TestTempDir::new("npm-string-bin");
    let node_modules = tmp.path().join("node_modules");
    fake_npm_package(
        &node_modules,
        "@almadar-io/verify-tool",
        "1.0.0",
        Some(serde_json::json!("./dist/index.js")),
    );

    let user_store = tmp.path().join("unused-user-store");
    let pkg = find_npm_package("@almadar-io/verify-tool", tmp.path(), &user_store).unwrap();
    assert_eq!(pkg.name, "@almadar-io/verify-tool");
    let root = fs::canonicalize(node_modules.join("@almadar-io/verify-tool")).unwrap();
    assert_eq!(pkg.root, root);
    assert_eq!(pkg.bin.len(), 1);
    let bin_path = pkg.bin.get("verify-tool").unwrap();
    assert_eq!(bin_path, &root.join("./dist/index.js"));
    assert!(
        !bin_path
            .components()
            .any(|c| c == std::path::Component::CurDir),
        "manifest `./` prefix must not survive into the resolved bin path, got {}",
        bin_path.display()
    );
}

#[test]
fn find_npm_package_object_bin_has_all_entries() {
    let tmp = TestTempDir::new("npm-object-bin");
    let node_modules = tmp.path().join("node_modules");
    fake_npm_package(
        &node_modules,
        "multi-bin-pkg",
        "1.0.0",
        Some(serde_json::json!({
            "cmd-a": "./bin/a.js",
            "cmd-b": "./bin/b.js",
        })),
    );

    let user_store = tmp.path().join("unused-user-store");
    let pkg = find_npm_package("multi-bin-pkg", tmp.path(), &user_store).unwrap();
    let root = fs::canonicalize(node_modules.join("multi-bin-pkg")).unwrap();
    assert_eq!(pkg.bin.len(), 2);
    assert_eq!(pkg.bin.get("cmd-a"), Some(&root.join("./bin/a.js")));
    assert_eq!(pkg.bin.get("cmd-b"), Some(&root.join("./bin/b.js")));
}

#[test]
#[cfg(unix)]
fn find_npm_package_symlinked_entry_reports_is_link_and_realpath() {
    use std::os::unix::fs::symlink;

    let tmp = TestTempDir::new("npm-symlink");
    let real_root = tmp.path().join("real-packages");
    fs::create_dir_all(&real_root).unwrap();
    let real_pkg_dir = fake_npm_package(&real_root, "verify-tool", "1.0.0", None);

    let node_modules = tmp.path().join("node_modules");
    fs::create_dir_all(&node_modules).unwrap();
    symlink(&real_pkg_dir, node_modules.join("verify-tool")).unwrap();

    let user_store = tmp.path().join("unused-user-store");
    let pkg = find_npm_package("verify-tool", tmp.path(), &user_store).unwrap();
    assert!(pkg.is_link);
    assert_eq!(pkg.root, fs::canonicalize(&real_pkg_dir).unwrap());
}

#[test]
fn find_npm_package_missing_or_unparseable_returns_none() {
    let tmp = TestTempDir::new("npm-missing-unparseable");
    let node_modules = tmp.path().join("node_modules");
    fs::create_dir_all(&node_modules).unwrap();
    let user_store = tmp.path().join("unused-user-store");

    assert!(find_npm_package("does-not-exist", tmp.path(), &user_store).is_none());

    let bad_pkg_dir = node_modules.join("bad-json-pkg");
    fs::create_dir_all(&bad_pkg_dir).unwrap();
    fs::write(bad_pkg_dir.join("package.json"), "{ not valid json").unwrap();
    assert!(find_npm_package("bad-json-pkg", tmp.path(), &user_store).is_none());
}

fn set_language_range(pkg_dir: &Path, range: &str) {
    let raw = fs::read_to_string(pkg_dir.join("package.json")).unwrap();
    let mut json: Value = from_json_str(&raw).unwrap();
    json["orb"]["language"] = Value::String(range.to_string());
    fs::write(pkg_dir.join("package.json"), serde_json::to_string_pretty(&json).unwrap()).unwrap();
}

#[test]
fn discovery_refuses_a_package_whose_language_range_the_installed_core_misses() {
    let tmp = TestTempDir::new("language-range-excluded");
    let node_modules = tmp.path().join("node_modules");
    let pkg = fake_package(&node_modules, "pkg-a", "pa", "1.0.0");
    set_language_range(&pkg, "^2");

    let err = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap_err();
    match &err {
        DiscoverError::IncompatibleLanguage { package, range, language } => {
            assert_eq!(package, "pkg-a");
            assert_eq!(range, "^2");
            assert_eq!(language, "1.9.0");
        }
        other => panic!("expected IncompatibleLanguage, got {other:?}"),
    }
    assert_eq!(err.code(), crate::language_data::CODE_INCOMPATIBLE);
    let text = err.to_string();
    assert!(text.contains("pkg-a") && text.contains("^2") && text.contains("1.9.0"), "{text}");
}

#[test]
fn control_a_package_loads_whatever_the_orb_release_when_its_language_range_holds() {
    let tmp = TestTempDir::new("language-range-included");
    let node_modules = tmp.path().join("node_modules");
    let pkg = fake_package(&node_modules, "pkg-a", "pa", "1.0.0");
    set_language_range(&pkg, ">=1.0.0, <2.0.0");

    let packages = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap();
    assert_eq!(packages.len(), 1);
}

#[test]
fn edge_a_package_still_declaring_compiler_and_no_language_is_invalid() {
    let tmp = TestTempDir::new("language-range-missing");
    let node_modules = tmp.path().join("node_modules");
    let pkg = fake_package(&node_modules, "pkg-a", "pa", "1.0.0");
    let raw = fs::read_to_string(pkg.join("package.json")).unwrap();
    let mut json: Value = from_json_str(&raw).unwrap();
    let orb = json["orb"].as_object_mut().unwrap();
    orb.remove("language");
    orb.insert("compiler".into(), Value::String(">=4.10.0".into()));
    fs::write(pkg.join("package.json"), json.to_string()).unwrap();

    let err = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap_err();
    assert!(err.to_string().contains("language"), "{err}");
}

#[test]
fn edge_a_package_with_no_core_installed_names_core_not_installed() {
    let tmp = TestTempDir::new("language-no-core");
    let node_modules = tmp.path().join("node_modules");
    fake_package(&node_modules, "pkg-a", "pa", "1.0.0");
    fs::remove_dir_all(node_modules.join("@almadar/core")).unwrap();

    let err = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap_err();
    assert_eq!(err.code(), crate::language_data::CODE_NOT_INSTALLED, "{err}");
}

#[test]
fn control_discovery_with_no_behavior_package_never_needs_core() {
    let tmp = TestTempDir::new("language-nothing");
    fs::create_dir_all(tmp.path().join("node_modules")).unwrap();
    assert!(discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap().is_empty());
}

#[test]
fn a_host_registers_its_release_once() {
    let first = crate::language_data::register_host_release("18.0.5");
    let again = crate::language_data::register_host_release("99.0.0");
    assert_eq!(again, Err(crate::language_data::running_version()), "the first registration wins");
    if first.is_ok() {
        assert_eq!(crate::language_data::running_version(), "18.0.5");
    }
}

#[test]
fn discovery_refuses_a_language_range_that_is_not_semver() {
    let tmp = TestTempDir::new("language-range-invalid");
    let node_modules = tmp.path().join("node_modules");
    let pkg = fake_package(&node_modules, "pkg-a", "pa", "1.0.0");
    set_language_range(&pkg, "latest-ish");

    let err = discover(tmp.path(), &tmp.path().join("unused-user-store")).unwrap_err();
    assert!(matches!(err, DiscoverError::InvalidPackageJson { .. }), "{err:?}");
}

/// A live behavior package laid out at `dir` itself (a checkout or a staged copy), not under a `node_modules`.
fn package_at(dir: &Path, name: &str, prefix: &str, version: &str) {
    fs::create_dir_all(dir.join("behaviors/lolo")).unwrap();
    let pkg_json = serde_json::json!({
        "name": name,
        "version": version,
        "orb": { "prefix": prefix, "source": "behaviors/lolo", "language": "^1.9" }
    });
    fs::write(
        dir.join("package.json"),
        serde_json::to_string_pretty(&pkg_json).unwrap(),
    )
    .unwrap();
}

#[test]
fn a_behavior_package_resolves_itself_before_the_user_store_copy() {
    let tmp = TestTempDir::new("self-before-store");
    let store = tmp.path().join("store");
    fake_package(
        &store.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );
    let stage = tmp.path().join("stage");
    package_at(&stage, "pkg-a", "pkg-a-prefix", "2.0.0");
    let start = stage.join("behaviors/lolo");

    let packages = discover(&start, &store).unwrap();
    let pkg = packages.iter().find(|p| p.name == "pkg-a").unwrap();
    assert_eq!(pkg.version, "2.0.0");
    assert_eq!(pkg.root, fs::canonicalize(&stage).unwrap());
}

#[test]
fn control_a_non_behavior_package_scope_still_resolves_the_user_store_copy() {
    let tmp = TestTempDir::new("plain-scope-store");
    let store = tmp.path().join("store");
    fake_package(
        &store.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );
    let app = tmp.path().join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("package.json"),
        r#"{"name":"app","version":"1.0.0"}"#,
    )
    .unwrap();

    let packages = discover(&app, &store).unwrap();
    let pkg = packages.iter().find(|p| p.name == "pkg-a").unwrap();
    assert_eq!(pkg.version, "1.0.0");
}

#[test]
fn edge_only_the_nearest_package_scope_counts_so_a_plain_package_inside_shadows_the_outer_one() {
    let tmp = TestTempDir::new("nearest-scope");
    let store = tmp.path().join("store");
    fake_package(
        &store.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );
    let stage = tmp.path().join("stage");
    package_at(&stage, "pkg-a", "pkg-a-prefix", "2.0.0");
    let inner = stage.join("tools");
    fs::create_dir_all(&inner).unwrap();
    fs::write(
        inner.join("package.json"),
        r#"{"name":"tools","version":"1.0.0"}"#,
    )
    .unwrap();

    let packages = discover(&inner, &store).unwrap();
    let pkg = packages.iter().find(|p| p.name == "pkg-a").unwrap();
    assert_eq!(pkg.version, "1.0.0");
}

#[test]
fn edge_the_package_itself_wins_over_an_installed_copy_in_its_own_node_modules() {
    let tmp = TestTempDir::new("self-before-local");
    let store = tmp.path().join("store");
    let stage = tmp.path().join("stage");
    package_at(&stage, "pkg-a", "pkg-a-prefix", "2.0.0");
    fake_package(
        &stage.join("node_modules"),
        "pkg-a",
        "pkg-a-prefix",
        "1.0.0",
    );

    let packages = discover(&stage, &store).unwrap();
    let pkg = packages.iter().find(|p| p.name == "pkg-a").unwrap();
    assert_eq!(pkg.version, "2.0.0");
    assert_eq!(pkg.root, fs::canonicalize(&stage).unwrap());
}

fn walks_of(root: &Path) -> usize {
    REGISTRY_WALKS.with(|walks| walks.borrow().get(root).copied().unwrap_or(0))
}

#[test]
fn a_registry_is_walked_once_while_its_folders_are_unchanged() {
    let reads = crate::read_set::ReadRecorder::new();
    let dir = TestTempDir::new("registry-memo");
    let root = dir.0.join("lolo");
    fs::create_dir_all(root.join("ui/atoms")).unwrap();
    fs::write(root.join("ui/atoms/std-a.lolo"), "app std-a []").unwrap();
    let source = RegistrySource::Live(root.clone());
    let first = index_registry_source(&source, &reads).unwrap();
    let second = index_registry_source(&source, &reads).unwrap();
    assert_eq!(first, second);
    assert_eq!(walks_of(&root), 1, "the second index is the first one, not a second walk");
}

#[test]
fn a_behavior_added_or_removed_in_a_nested_folder_is_seen_by_the_next_index() {
    let reads = crate::read_set::ReadRecorder::new();
    let dir = TestTempDir::new("registry-memo-change");
    let root = dir.0.join("lolo");
    fs::create_dir_all(root.join("ui/atoms")).unwrap();
    fs::write(root.join("ui/atoms/std-a.lolo"), "app std-a []").unwrap();
    let source = RegistrySource::Live(root.clone());
    index_registry_source(&source, &reads).unwrap();
    fs::write(root.join("ui/atoms/std-b.lolo"), "app std-b []").unwrap();
    assert!(index_registry_source(&source, &reads).unwrap().contains_key("std-b"), "an added behavior is indexed");
    fs::remove_file(root.join("ui/atoms/std-a.lolo")).unwrap();
    assert!(!index_registry_source(&source, &reads).unwrap().contains_key("std-a"), "a removed behavior is gone");
    fs::create_dir_all(root.join("ui/organisms")).unwrap();
    fs::write(root.join("ui/organisms/std-c.lolo"), "app std-c []").unwrap();
    assert!(index_registry_source(&source, &reads).unwrap().contains_key("std-c"), "a behavior in a new folder is indexed");
}

#[test]
fn a_memoized_index_still_counts_its_folders_as_read() {
    let recorder = crate::read_set::ReadRecorder::new();
    let dir = TestTempDir::new("registry-memo-reads");
    let root = dir.0.join("lolo");
    fs::create_dir_all(root.join("ui")).unwrap();
    fs::write(root.join("ui/std-a.lolo"), "app std-a []").unwrap();
    let source = RegistrySource::Live(root.clone());
    index_registry_source(&source, &recorder).unwrap();
    recorder.begin();
    index_registry_source(&source, &recorder).unwrap();
    let reads = recorder.end();
    assert!(reads.paths().any(|p| p.ends_with("ui")), "a cache keyed on these reads sees the folder change");
}

fn library(name: &str) -> (TestTempDir, RegistrySource) {
    let dir = TestTempDir::new(name);
    let root = dir.0.join("lolo");
    fs::create_dir_all(root.join("ui")).unwrap();
    fs::create_dir_all(root.join("game")).unwrap();
    fs::write(root.join("ui/std-a.lolo"), "app std-a []").unwrap();
    (dir, RegistrySource::Live(root))
}

/// What a result that looked `name` up rests on.
fn reads_of_a_lookup(source: &RegistrySource, name: &str) -> crate::read_set::ReadSet {
    let recorder = crate::read_set::ReadRecorder::new();
    recorder.begin();
    registry_file(source, name, &recorder).unwrap();
    recorder.end()
}

#[test]
fn a_looked_up_name_stays_current_when_an_unrelated_behavior_is_added() {
    let (dir, source) = library("lookup-unrelated");
    let reads = reads_of_a_lookup(&source, "std-a");
    fs::write(dir.0.join("lolo/game/new-game.lolo"), "app new-game []").unwrap();
    fs::write(dir.0.join("lolo/ui/std-b.lolo"), "app std-b []").unwrap();
    assert!(crate::read_set::ReadRecorder::new().is_current(&reads), "a behavior nobody looked up threw the result away");
}

#[test]
fn control_a_looked_up_name_goes_stale_when_its_file_moves_leaves_or_appears() {
    let (dir, source) = library("lookup-moved");
    let current = |reads: &crate::read_set::ReadSet| crate::read_set::ReadRecorder::new().is_current(reads);
    let (found, missed) = (reads_of_a_lookup(&source, "std-a"), reads_of_a_lookup(&source, "std-b"));
    assert!(current(&found) && current(&missed));
    fs::write(dir.0.join("lolo/ui/std-b.lolo"), "app std-b []").unwrap();
    assert!(!current(&missed), "a name that was missing is found now");
    fs::rename(dir.0.join("lolo/ui/std-a.lolo"), dir.0.join("lolo/game/std-a.lolo")).unwrap();
    assert!(!current(&found), "the name leads to another file now");
    fs::remove_file(dir.0.join("lolo/game/std-a.lolo")).unwrap();
    assert!(!current(&found), "the name leads nowhere now");
}

#[test]
fn a_looked_up_name_survives_being_stored_and_read_back() {
    let (dir, source) = library("lookup-stored");
    let reads = reads_of_a_lookup(&source, "std-a");
    let back: crate::read_set::ReadSet = serde_json::from_str(&serde_json::to_string(&reads).unwrap()).unwrap();
    assert!(crate::read_set::ReadRecorder::new().is_current(&back));
    fs::remove_file(dir.0.join("lolo/ui/std-a.lolo")).unwrap();
    assert!(!crate::read_set::ReadRecorder::new().is_current(&back), "control: the stored lookup is checked");
}

/// Two pieces of work read one library that changes before each lookup: each keeps the listing it began with.
#[test]
fn a_library_that_changes_under_a_piece_of_work_is_not_walked_at_every_lookup() {
    let (dir, source) = library("lookup-epoch");
    let root = source.root().to_path_buf();
    let (first, second) = (crate::read_set::ReadRecorder::new(), crate::read_set::ReadRecorder::new());
    let _first = first.epoch();
    registry_file(&source, "std-a", &first).unwrap();
    fs::write(dir.0.join("lolo/ui/std-b.lolo"), "app std-b []").unwrap();
    let _second = second.epoch();
    for round in 0..20 {
        assert!(registry_file(&source, "std-a", &first).unwrap().is_some());
        assert!(registry_file(&source, "std-b", &first).unwrap().is_none(), "the first work keeps the listing it began with");
        assert!(registry_file(&source, "std-b", &second).unwrap().is_some(), "work begun after the change sees it");
        fs::write(dir.0.join(format!("lolo/game/new-{round}.lolo")), "app new []").unwrap();
    }
    assert_eq!(walks_of(&root), 2, "one walk for the first listing, one for the changed one");
}

#[test]
fn a_failed_listing_rests_on_the_folders_that_made_it_fail() {
    let (dir, source) = library("lookup-duplicate");
    let twin = dir.0.join("lolo/game/std-a.lolo");
    fs::write(&twin, "app std-a []").unwrap();
    let recorder = crate::read_set::ReadRecorder::new();
    recorder.begin();
    assert!(matches!(registry_file(&source, "std-b", &recorder), Err(DiscoverError::DuplicateBehaviorName { .. })));
    let reads = recorder.end();
    let current = || crate::read_set::ReadRecorder::new().is_current(&reads);
    assert!(current(), "control: the two files still claim one name");
    fs::remove_file(&twin).unwrap();
    assert!(!current(), "the cause is gone, so a kept failure is asked again");
}
