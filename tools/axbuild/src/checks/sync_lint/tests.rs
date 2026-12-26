use std::{
    fs,
    path::{Path, PathBuf},
};

use cargo_metadata::Package;

use super::{
    git::{SyncLintSelection, select_sync_lint_files_for_paths, workspace_rust_source_files},
    locks::Policy,
    parser::{analyze_file, files_findings},
    rules::{Finding, Rule},
};

fn package(root: &Path, name: &str) -> Package {
    let value = serde_json::json!({
        "name": name,
        "version": "0.1.0",
        "id": format!("{name} 0.1.0 (path+file://{}/crates/{name})", root.display()),
        "license": null,
        "license_file": null,
        "description": null,
        "source": null,
        "dependencies": [],
        "targets": [{
            "kind": ["lib"],
            "crate_types": ["lib"],
            "name": name,
            "src_path": format!("{}/crates/{name}/src/lib.rs", root.display()),
            "edition": "2021",
            "doc": true,
            "doctest": true,
            "test": true
        }],
        "features": serde_json::Map::new(),
        "manifest_path": format!("{}/crates/{name}/Cargo.toml", root.display()),
        "metadata": null,
        "publish": null,
        "authors": [],
        "categories": [],
        "keywords": [],
        "readme": null,
        "repository": null,
        "homepage": null,
        "documentation": null,
        "edition": "2021",
        "links": null,
        "default_run": null,
        "rust_version": null
    });
    serde_json::from_value(value).unwrap()
}

fn findings(source: &str) -> Vec<Finding> {
    let syntax = syn::parse_file(source).unwrap();
    analyze_file(Path::new("test.rs"), source, &syntax).findings
}

#[test]
fn incremental_selection_keeps_changed_rust_files() {
    let root = tempfile::tempdir().unwrap();
    let src_dir = root.path().join("crates/alpha/src");
    fs::create_dir_all(&src_dir).unwrap();
    let lib = src_dir.join("lib.rs");
    fs::write(&lib, "").unwrap();
    let packages = vec![package(root.path(), "alpha")];

    let selection = select_sync_lint_files_for_paths(
        root.path(),
        &packages,
        [PathBuf::from("crates/alpha/src/lib.rs")],
    )
    .unwrap();

    assert_eq!(selection, SyncLintSelection::Files(vec![lib]));
}

#[test]
fn incremental_selection_skips_changed_non_rust_package_files() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("crates/alpha/src")).unwrap();
    let packages = vec![package(root.path(), "alpha")];

    let selection = select_sync_lint_files_for_paths(
        root.path(),
        &packages,
        [PathBuf::from("crates/alpha/README.md")],
    )
    .unwrap();

    assert_eq!(selection, SyncLintSelection::Files(Vec::new()));
}

#[test]
fn incremental_selection_falls_back_for_global_rust_files() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("crates/alpha/src")).unwrap();
    fs::write(root.path().join("build.rs"), "").unwrap();
    let packages = vec![package(root.path(), "alpha")];

    let selection =
        select_sync_lint_files_for_paths(root.path(), &packages, [PathBuf::from("build.rs")])
            .unwrap();

    assert!(matches!(
        selection,
        SyncLintSelection::All { reason: Some(reason) } if reason.contains("build.rs")
    ));
}

#[test]
fn workspace_source_files_are_deduplicated_for_nested_packages() {
    let root = tempfile::tempdir().unwrap();
    let alpha_src = root.path().join("crates/alpha/src");
    let beta_src = root.path().join("crates/alpha/beta/src");
    fs::create_dir_all(&alpha_src).unwrap();
    fs::create_dir_all(&beta_src).unwrap();
    let alpha_lib = alpha_src.join("lib.rs");
    let beta_lib = beta_src.join("lib.rs");
    fs::write(&alpha_lib, "").unwrap();
    fs::write(&beta_lib, "").unwrap();
    let packages = vec![
        package(root.path(), "alpha"),
        package(root.path(), "alpha/beta"),
    ];

    let files = workspace_rust_source_files(&packages).unwrap();

    assert_eq!(files, vec![beta_lib, alpha_lib]);
}

#[test]
fn lock_policy_matches_cargo_aliases_and_only_permits_registered_adapters() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let src = root.join("crates/alpha/src");
    fs::create_dir_all(&src).unwrap();
    let adapter = src.join("adapter.rs");
    let lib = src.join("lib.rs");
    fs::write(
        &adapter,
        r#"pub use foreign::RawMutex;
unsafe impl<C> RawMutex for Sleeping<C> {}
unsafe impl RawMutex for ArbitrarySpin {}
unsafe impl foreign::RawRwLock for Sleeping<()> {}
"#,
    )
    .unwrap();
    fs::write(
        &lib,
        r#"use foreign::{Mutex as Bypass};
pub use local::{Internal as External};
type Device = busy::Mutex<()>;
use busy::{Once, RwLock as ReadWrite};
use crate::spin::Mutex;
#[cfg(test)] use test_locks::Mutex;
use foreign::Mutex;
"#,
    )
    .unwrap();

    let mut alpha = package(root, "alpha");
    for (name, rename, kind) in [
        ("lock_api", "foreign", "normal"),
        ("spin", "busy", "normal"),
        ("spin", "test_locks", "dev"),
    ] {
        alpha.dependencies.push(
            serde_json::from_value(serde_json::json!({
                "name": name, "rename": rename, "req": "*", "kind": kind,
                "optional": false, "uses_default_features": true, "features": [],
            }))
            .unwrap(),
        );
    }
    let packages = [alpha];
    let files = vec![adapter, lib];
    let disabled = Policy::load(&serde_json::Value::Null, root, &packages).unwrap();
    assert!(
        files_findings(files.clone(), disabled.as_ref())
            .unwrap()
            .is_empty()
    );

    let config = serde_json::json!({"axbuild": {"sync-lint": {
        "lock-adapters": {"crates/alpha/src/adapter.rs": ["Sleeping"]},
        "lock-api-reexports": {"crates/alpha/src/adapter.rs": ["RawMutex"]},
        "private-lock-types": ["Internal"]
    }}});
    let policy = Policy::load(&config, root, &packages).unwrap();
    let found = files_findings(files, policy.as_ref()).unwrap();
    assert!(
        found
            .iter()
            .all(|finding| finding.rule == Rule::LockBoundary)
    );
    let mut lines = found
        .iter()
        .map(|finding| {
            (
                finding.path.file_name().unwrap().to_str().unwrap(),
                finding.line,
            )
        })
        .collect::<Vec<_>>();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            ("adapter.rs", 3),
            ("adapter.rs", 4),
            ("lib.rs", 1),
            ("lib.rs", 2),
            ("lib.rs", 3),
            ("lib.rs", 4),
            ("lib.rs", 7),
        ]
    );

    // A manifest-only change must fail even with an empty incremental source set.
    let unregistered = serde_json::json!({"axbuild": {"sync-lint": {"lock-adapters": {}}}});
    assert!(Policy::load(&unregistered, root, &packages).is_err());

    let client = serde_json::json!({"axbuild": {"sync-lint": {
        "lock-adapters": {"crates/alpha/src/lib.rs": []}
    }}});
    let [mut wrapped] = packages.clone();
    wrapped.dependencies[0].name = "spinning_top".into();
    assert!(Policy::load(&config, root, std::slice::from_ref(&wrapped)).is_err());
    let [client_package] = packages;
    let policy = Policy::load(&client, root, &[client_package]).unwrap();
    let lib = src.join("lib.rs");
    fs::write(&lib, "use ax_sync::lock_api::SleepingMutexAdapter;").unwrap();
    assert!(
        files_findings(vec![lib.clone()], policy.as_ref())
            .unwrap()
            .is_empty()
    );
    fs::write(
        &lib,
        "unsafe impl lock_api::RawMutex for SleepingMutexAdapter<()> {}",
    )
    .unwrap();
    let found = files_findings(vec![lib], policy.as_ref()).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].rule, Rule::LockBoundary);
}

#[test]
fn lock_adapter_permissions_are_limited_by_file_and_backend_type() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let src = root.join("crates/alpha/src");
    fs::create_dir_all(&src).unwrap();
    let lock_api = src.join("lock_api.rs");
    let atomic_raw = src.join("atomic_raw.rs");
    let host_blocking = src.join("host_blocking.rs");
    let unregistered = src.join("unregistered.rs");

    fs::write(
        &lock_api,
        "pub use foreign::{RawMutex, RawRwLock};\npub use foreign::MutexGuard;\n",
    )
    .unwrap();
    fs::write(
        &atomic_raw,
        "unsafe impl rsext4::sync::RawMutex for FixtureRawMutex {}\nunsafe impl \
         rsext4::sync::RawMutex for ArbitraryRawMutex {}\nunsafe impl rsext4::sync::RawRwLock for \
         FixtureRawMutex {}\n",
    )
    .unwrap();
    fs::write(
        &host_blocking,
        "unsafe impl rsext4::sync::RawMutex for HostBlockingRawMutex {}\n",
    )
    .unwrap();
    fs::write(
        &unregistered,
        "pub use foreign::RawRwLock;\nunsafe impl rsext4::sync::RawMutex for UnregisteredRawMutex \
         {}\n",
    )
    .unwrap();

    let mut alpha = package(root, "alpha");
    alpha.dependencies.push(
        serde_json::from_value(serde_json::json!({
            "name": "lock_api", "rename": "foreign", "req": "0.5",
            "kind": "normal", "optional": false,
            "uses_default_features": false, "features": [],
        }))
        .unwrap(),
    );
    let packages = [alpha];
    let config = serde_json::json!({"axbuild": {"sync-lint": {
        "lock-adapters": {
            "crates/alpha/src/lock_api.rs": [],
            "crates/alpha/src/atomic_raw.rs": ["FixtureRawMutex"],
            "crates/alpha/src/host_blocking.rs": ["HostBlockingRawMutex"]
        },
        "lock-api-reexports": {
            "crates/alpha/src/lock_api.rs": ["RawMutex", "RawRwLock"]
        }
    }}});
    let policy = Policy::load(&config, root, &packages).unwrap();
    let found = files_findings(
        vec![lock_api, atomic_raw, host_blocking, unregistered],
        policy.as_ref(),
    )
    .unwrap();

    assert_eq!(found.len(), 6);
    assert!(
        found
            .iter()
            .all(|finding| finding.rule == Rule::LockBoundary)
    );
    assert!(
        found
            .iter()
            .all(|finding| finding.path.file_name().unwrap() != "host_blocking.rs")
    );
}

#[test]
fn reports_relaxed_wait_condition_in_wait_until() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicUsize, Ordering};

fn demo(wq: WaitQueue, counter: &AtomicUsize) {
    wq.wait_until(|| counter.load(Ordering::Relaxed) == 1);
}
"#,
    );

    assert!(
        findings
            .iter()
            .any(|finding| finding.rule == Rule::WaitCondition)
    );
}

#[test]
fn reports_relaxed_wait_condition_in_blocking_loop() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn demo(flag: &AtomicBool) {
    while !flag.load(Ordering::Relaxed) {
        core::hint::spin_loop();
    }
}
"#,
    );

    assert!(
        findings
            .iter()
            .any(|finding| finding.rule == Rule::WaitCondition)
    );
}

#[test]
fn reports_relaxed_publish_before_notify() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn demo(flag: &AtomicBool, wq: WaitQueue) {
    flag.store(true, Ordering::Relaxed);
    wq.notify_all(true);
}
"#,
    );

    assert!(
        findings
            .iter()
            .any(|finding| finding.rule == Rule::PublishBeforeNotify)
    );
}

#[test]
fn ignores_release_wait_conditions() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicUsize, Ordering};

fn demo(wq: WaitQueue, counter: &AtomicUsize) {
    wq.wait_until(|| counter.load(Ordering::Acquire) == 1);
}
"#,
    );

    assert!(findings.is_empty());
}

#[test]
fn respects_ignore_comment() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicUsize, Ordering};

fn demo(wq: WaitQueue, counter: &AtomicUsize) {
    // sync-lint: ignore suspicious_relaxed_wait_condition
    wq.wait_until(|| counter.load(Ordering::Relaxed) == 1);
}
"#,
    );

    assert!(findings.is_empty());
}

#[test]
fn reports_relaxed_mixed_ordering_for_sync_wait_variable() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn demo(flag: &AtomicBool, wq: WaitQueue) {
    flag.store(true, Ordering::Relaxed);
    wq.wait_until(|| flag.load(Ordering::Acquire));
}
"#,
    );

    assert!(
        findings
            .iter()
            .any(|finding| finding.rule == Rule::MixedOrdering)
    );
}

#[test]
fn reports_relaxed_mixed_ordering_after_publish_notify() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn demo(flag: &AtomicBool, wq: WaitQueue) {
    flag.store(true, Ordering::Release);
    wq.notify_all(true);
    let _ = flag.load(Ordering::Relaxed);
}
"#,
    );

    assert!(
        findings
            .iter()
            .any(|finding| finding.rule == Rule::MixedOrdering)
    );
}

#[test]
fn reports_mixed_ordering_for_receiver_field_across_methods() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

struct Runtime {
    ready: AtomicBool,
    wq: WaitQueue,
}

impl Runtime {
    fn wait(&self) {
        self.wq.wait_until(|| self.ready.load(Ordering::Acquire));
    }

    fn check(&self) {
        let _ = self.ready.load(Ordering::Relaxed);
    }
}
"#,
    );

    assert!(
        findings
            .iter()
            .any(|finding| finding.rule == Rule::MixedOrdering)
    );
}

#[test]
fn keeps_same_receiver_field_names_separate_across_impl_types() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

struct Runtime {
    ready: AtomicBool,
    wq: WaitQueue,
}

struct Stats {
    ready: AtomicBool,
}

impl Runtime {
    fn wait(&self) {
        self.wq.wait_until(|| self.ready.load(Ordering::Acquire));
    }
}

impl Stats {
    fn check(&self) {
        let _ = self.ready.load(Ordering::Relaxed);
    }
}
"#,
    );

    assert!(findings.is_empty());
}

#[test]
fn ignores_mixed_ordering_for_different_function_bindings_with_same_name() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn sync_path(flag: &AtomicBool, wq: WaitQueue) {
    flag.store(true, Ordering::Relaxed);
    wq.wait_until(|| flag.load(Ordering::Acquire));
}

fn stats_path(flag: &AtomicBool) {
    let _ = flag.load(Ordering::Relaxed);
}
"#,
    );

    let mixed = findings
        .iter()
        .filter(|finding| finding.rule == Rule::MixedOrdering)
        .count();
    assert_eq!(
        mixed, 1,
        "the unrelated stats_path binding must not add a MixedOrdering finding"
    );
}

#[test]
fn ignores_mixed_ordering_for_shadowed_binding_in_inner_scope() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn demo(flag: &AtomicBool, wq: WaitQueue) {
    flag.store(true, Ordering::Relaxed);
    wq.wait_until(|| flag.load(Ordering::Acquire));

    {
        let flag = AtomicBool::new(false);
        let _ = flag.load(Ordering::Relaxed);
    }
}
"#,
    );

    let mixed = findings
        .iter()
        .filter(|finding| finding.rule == Rule::MixedOrdering)
        .count();
    assert_eq!(
        mixed, 1,
        "the shadowed inner binding must not add a MixedOrdering finding"
    );
}

#[test]
fn ignores_mixed_ordering_without_sync_intent() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicU64, Ordering};

struct PollFrequencyController {
    consecutive_idle: AtomicU64,
}

impl PollFrequencyController {
    fn current_interval(&self) -> u64 {
        self.consecutive_idle.load(Ordering::Relaxed)
    }

    fn on_event(&self) {
        self.consecutive_idle.store(0, Ordering::Release);
    }
}
"#,
    );

    assert!(findings.is_empty());
}

#[test]
fn ignores_compare_exchange_failure_ordering() {
    let findings = findings(
        r#"
use core::sync::atomic::{AtomicBool, Ordering};

fn demo(flag: &AtomicBool) {
    while flag.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }

    let _ = flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed);
}
"#,
    );

    assert!(findings.is_empty());
}
