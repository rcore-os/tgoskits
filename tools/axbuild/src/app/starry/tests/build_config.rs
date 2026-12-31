use tempfile::tempdir;

use super::{discover_case_build_config, discover_optional_build_config};
use crate::starry::app::test_support::write_case_file;

const TEST_TARGET: &str = "aarch64-unknown-none-softfloat";

fn minimal_build_config(target: &str) -> String {
    format!("target = \"{target}\"\nenv = {{}}\nfeatures = []\nlog = \"Info\"\n")
}

#[test]
fn qemu_build_config_prefers_variant_and_falls_back_to_base() {
    let root = tempdir().unwrap();
    let variant = write_case_file(
        root.path(),
        "preferred",
        "build-aarch64-unknown-none-softfloat-qemu.toml",
        &minimal_build_config(TEST_TARGET),
    );
    write_case_file(
        root.path(),
        "preferred",
        "build-aarch64-unknown-none-softfloat.toml",
        &minimal_build_config(TEST_TARGET),
    );
    let fallback_path = write_case_file(
        root.path(),
        "fallback",
        "build-aarch64-unknown-none-softfloat.toml",
        &minimal_build_config(TEST_TARGET),
    );

    let preferred = discover_optional_build_config(
        root.path(),
        &root.path().join("apps/starry/preferred"),
        TEST_TARGET,
    )
    .unwrap()
    .unwrap();
    assert_eq!(preferred.source.path(), Some(variant.as_path()));
    assert_eq!(preferred.config.common.target.as_deref(), Some(TEST_TARGET));

    let fallback = discover_optional_build_config(
        root.path(),
        &root.path().join("apps/starry/fallback"),
        TEST_TARGET,
    )
    .unwrap()
    .unwrap();
    assert_eq!(fallback.source.path(), Some(fallback_path.as_path()));
}

#[test]
fn qemu_build_config_honors_nearest_directory() {
    let root = tempdir().unwrap();
    let nearest = write_case_file(
        root.path(),
        "nested/case",
        "build-aarch64-unknown-none-softfloat.toml",
        &minimal_build_config(TEST_TARGET),
    );
    write_case_file(
        root.path(),
        "nested",
        "build-aarch64-unknown-none-softfloat-qemu.toml",
        &minimal_build_config(TEST_TARGET),
    );

    let input = discover_optional_build_config(
        root.path(),
        &root.path().join("apps/starry/nested/case"),
        TEST_TARGET,
    )
    .unwrap()
    .unwrap();

    assert_eq!(input.source.path(), Some(nearest.as_path()));
}

#[test]
fn qemu_build_config_rejects_mismatched_toml_target() {
    let root = tempdir().unwrap();
    for (case_name, filename) in [
        ("base-mismatch", "build-aarch64-unknown-none-softfloat.toml"),
        (
            "qemu-mismatch",
            "build-aarch64-unknown-none-softfloat-qemu.toml",
        ),
    ] {
        write_case_file(
            root.path(),
            case_name,
            filename,
            &minimal_build_config("x86_64-unknown-none"),
        );

        let err = discover_optional_build_config(
            root.path(),
            &root.path().join("apps/starry").join(case_name),
            TEST_TARGET,
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.contains(&format!("does not match filename target `{TEST_TARGET}`")),
            "unexpected error: {err}"
        );
    }
}

#[test]
fn board_build_config_discovery_excludes_qemu_variants() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "qemu-only",
        "build-aarch64-unknown-none-softfloat-qemu.toml",
        &minimal_build_config(TEST_TARGET),
    );
    let err = discover_case_build_config(
        root.path(),
        &root.path().join("apps/starry/qemu-only"),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("does not provide a build-<target>.toml config"),
        "unexpected error: {err}"
    );

    write_case_file(
        root.path(),
        "mixed",
        "build-aarch64-unknown-none-softfloat-qemu.toml",
        &minimal_build_config(TEST_TARGET),
    );
    let board = write_case_file(
        root.path(),
        "mixed",
        "build-aarch64-unknown-none-softfloat.toml",
        &minimal_build_config(TEST_TARGET),
    );
    let (input, target) =
        discover_case_build_config(root.path(), &root.path().join("apps/starry/mixed"), None)
            .unwrap();
    assert_eq!(input.source.path(), Some(board.as_path()));
    assert_eq!(target, TEST_TARGET);
}

#[test]
fn qemu_build_config_keeps_legacy_rejection() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "legacy",
        ".build-aarch64-unknown-none-softfloat.toml",
        &minimal_build_config(TEST_TARGET),
    );

    let err = discover_optional_build_config(
        root.path(),
        &root.path().join("apps/starry/legacy"),
        TEST_TARGET,
    )
    .unwrap_err()
    .to_string();

    assert!(
        err.contains("unsupported legacy build config"),
        "unexpected error: {err}"
    );
}

#[test]
fn rejects_mismatched_build_target_filename() {
    let root = tempdir().unwrap();
    write_case_file(root.path(), "demo", "init.sh", "echo hello\n");
    write_case_file(
        root.path(),
        "demo",
        "board-orangepi-5-plus.toml",
        "board_type = \"OrangePi-5-Plus\"\nshell_prefix = \"root@starry:/root #\"\n",
    );
    write_case_file(
        root.path(),
        "demo",
        "build-aarch64-unknown-none-softfloat.toml",
        "target = \"x86_64-unknown-none\"\nenv = {}\nfeatures = []\nlog = \"Info\"\n",
    );

    let err = discover_case_build_config(
        root.path(),
        &root.path().join("apps/starry/demo"),
        Some("aarch64-unknown-none-softfloat"),
    )
    .unwrap_err()
    .to_string();

    assert!(err.contains("does not match filename target"));
}
