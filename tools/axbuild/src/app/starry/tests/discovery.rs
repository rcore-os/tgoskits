use std::fs;

use tempfile::tempdir;

use super::catalog;
use crate::starry::app::test_support::{
    write_benchmark_case_file, write_case_file, write_minimal_board_case,
};

#[test]
fn catalog_inherits_manual_and_capability_policy_without_promoting_helpers() {
    let root = tempdir().unwrap();
    let root = root.path();
    write_case_file(root, "", "app.toml", "requires = ['root-cap']\n");
    let common = write_case_file(root, "", "shared.txt", "shared input");
    write_case_file(
        root,
        "group",
        "app.toml",
        "automatic = false\nrequires = ['group-cap']\ninputs = ['../shared.txt']\n",
    );
    write_case_file(root, "group/manual", "qemu-x86_64.toml", "args = []\n");
    write_case_file(
        root,
        "group/automatic",
        "app.toml",
        "automatic = true\nrequires = ['leaf-cap', 'root-cap']\n",
    );
    write_case_file(root, "group/automatic", "qemu-x86_64.toml", "args = []\n");
    write_case_file(root, "group/helper", "prebuild.sh", "exit 1\n");
    write_case_file(
        root,
        "group/manual/runner",
        "qemu-x86_64.toml",
        "args = []\n",
    );

    let entries = catalog(root).unwrap();
    assert_eq!(entries.len(), 2);
    let [automatic, manual] = entries.as_slice() else {
        unreachable!()
    };
    assert_eq!(automatic.id, "group/automatic");
    assert!(automatic.automatic);
    assert_eq!(automatic.requires, ["group-cap", "leaf-cap", "root-cap"]);
    assert_eq!(manual.id, "group/manual");
    assert!(!manual.automatic);
    assert_eq!(manual.requires, ["group-cap", "root-cap"]);
    for entry in entries {
        assert!(entry.inputs.contains(&common));
        assert!(entry.run.is_absolute());
    }
}

#[test]
fn apache_variants_keep_the_parent_preparation_and_do_not_shadow_nested_apps() {
    let root = tempdir().unwrap();
    let root = root.path();
    let host = write_case_file(root, "apache", "prebuild.sh", "exit 1\n");
    write_case_file(root, "apache", "qemu-x86_64.toml", "args = []\n");
    let all = write_case_file(root, "apache/qemu/all", "qemu-x86_64.toml", "args = []\n");
    let debug = write_case_file(
        root,
        "apache/qemu/debug",
        "qemu-x86_64-network.toml",
        "args = []\n",
    );
    let phase = write_case_file(
        root,
        "apache/qemu/phase",
        "qemu-x86_64-phase60.toml",
        "args = []\n",
    );
    write_case_file(root, "apache/nested", "qemu-aarch64.toml", "args = []\n");
    let guest = write_case_file(root, "apache/nested/c", "prebuild.sh", "exit 1\n");

    let entries = catalog(root).unwrap();
    assert_eq!(entries.len(), 5);
    for (variant, path) in [
        ("all", all),
        ("debug/network", debug),
        ("phase/phase60", phase),
    ] {
        let entry = entries.iter().find(|entry| entry.run == path).unwrap();
        assert_eq!(entry.id, "apache");
        assert_eq!(entry.target, "x86_64");
        assert_eq!(entry.variant.as_deref(), Some(variant));
        assert!(!entry.automatic);
        assert_eq!(entry.prepare.len(), 1);
        assert_eq!(entry.prepare[0].environment, "host");
        assert_eq!(entry.prepare[0].source.as_deref(), Some(host.as_path()));
    }
    let nested = entries
        .iter()
        .find(|entry| entry.id == "apache/nested")
        .unwrap();
    assert!(nested.automatic);
    assert!(
        nested
            .prepare
            .iter()
            .any(|step| step.environment == "guest" && step.source.as_ref() == Some(&guest))
    );
    assert!(
        !nested
            .prepare
            .iter()
            .any(|step| step.kind == "host-prebuild")
    );
}

#[test]
fn both_environments_bind_independently_and_benchmarks_are_always_manual() {
    let root = tempdir().unwrap();
    let root = root.path();
    write_case_file(root, "linux-perf", "qemu-aarch64.toml", "args = []\n");
    write_minimal_board_case(root, "linux-perf");
    write_benchmark_case_file(root, "linux-perf", "qemu-aarch64.toml", "args = []\n");

    let regular = catalog(root).unwrap();
    assert_eq!(regular.len(), 2);
    assert!(regular.iter().all(|entry| entry.id == "linux-perf"));
    let entries = super::discover(root, true).unwrap();
    assert_eq!(entries.len(), 3);
    let mut entries = entries.iter();
    let benchmark = entries.next().unwrap();
    assert_eq!(benchmark.id, "benchmark/linux-perf");
    assert!(!benchmark.automatic);
    let board = entries.next().unwrap();
    assert_eq!(
        (&*board.id, &*board.env, &*board.target),
        ("linux-perf", "board", "orangepi-5-plus")
    );
    assert_eq!(board.prepare.last().unwrap().environment, "board");
    assert!(board.build.as_ref().is_some_and(|path| path.is_absolute()));
    let qemu = entries.next().unwrap();
    assert_eq!(
        (&*qemu.id, &*qemu.env, &*qemu.target),
        ("linux-perf", "qemu", "aarch64")
    );
    assert!(qemu.automatic);
}

#[test]
fn duplicate_variant_identity_is_rejected() {
    let root = tempdir().unwrap();
    write_case_file(root.path(), "demo", "qemu-x86_64-smoke.toml", "args = []\n");
    write_case_file(root.path(), "demo", "other.toml", "args = []\n");
    write_case_file(
        root.path(),
        "demo",
        "app.toml",
        "[variants.smoke]\narch = 'x86_64'\nrun = 'other.toml'\n",
    );
    let error = catalog(root.path())
        .err()
        .expect("duplicate selectors must be rejected");
    assert!(error.to_string().contains("duplicate Starry app selection"));
}

#[test]
fn preparation_input_cannot_escape_workspace() {
    let sandbox = tempdir().unwrap();
    let root = sandbox.path().join("workspace");
    fs::write(sandbox.path().join("outside"), "not a workspace input").unwrap();
    write_case_file(&root, "demo", "qemu-x86_64.toml", "args = []\n");
    write_case_file(
        &root,
        "demo",
        "app.toml",
        "inputs = ['../../../../outside']\n",
    );
    let error = catalog(&root)
        .err()
        .expect("out-of-workspace inputs must be rejected");
    assert!(error.to_string().contains("escapes workspace"));
}
