use std::{fs, path::Path};

use tempfile::tempdir;

use super::{
    DEFAULT_ROOTFS_MIN_FREE_MIB, DefaultRootfsPreparation, RootfsPreparation,
    load_qemu_app_case_fields, qemu_app_rootfs_preparation,
};
use crate::starry::app::{
    ArgsAppQemu, StarryAppCase, catalog,
    test_support::{prepare_qemu_app_case, write_case_file, write_test_image_config},
};

fn target_dir(root: &Path) -> std::path::PathBuf {
    root.join("custom-target")
}

#[tokio::test]
async fn app_owned_rootfs_runs_declared_builder_without_default_rootfs() {
    let root = tempdir().unwrap();
    write_test_image_config(root.path());
    write_case_file(
        root.path(),
        "nixos",
        "qemu-x86_64.toml",
        r#"args = [
  "-drive",
  "id=disk0,if=none,format=raw,file=${workspace}/.tgos-images/rootfs-x86_64-nixos.img/rootfs-x86_64-nixos.img",
]
uefi = true
to_bin = true
fail_regex = []

[rootfs_preparation]
mode = "app-owned"
builder = "build-rootfs.sh"
target_arch = "x86_64"
"#,
    );
    write_case_file(
        root.path(),
        "nixos",
        "build-rootfs.sh",
        "#!/bin/sh\nset -eu\nprintf 'nixos-image' >\"$STARRY_ROOTFS\"\n",
    );
    let app = qemu_fixture(root.path(), "nixos");

    let case = prepare_qemu_app_case(root.path(), &target_dir(root.path()), &app, "x86_64")
        .await
        .unwrap();

    assert_eq!(fs::read(&case.rootfs_path).unwrap(), b"nixos-image");
    assert!(!root.path().join("custom-target/axbuild/rootfs").exists());
    assert!(!root.path().join("tmp/axbuild/rootfs").exists());
}

#[tokio::test]
async fn app_owned_rootfs_rejects_builder_that_does_not_publish_artifact() {
    let root = tempdir().unwrap();
    write_test_image_config(root.path());
    write_case_file(
        root.path(),
        "nixos",
        "qemu-x86_64.toml",
        r#"args = [
  "-drive",
  "id=disk0,if=none,format=raw,file=${workspace}/.tgos-images/rootfs-x86_64-nixos.img/rootfs-x86_64-nixos.img",
]
uefi = true
to_bin = true
fail_regex = []

[rootfs_preparation]
mode = "app-owned"
builder = "build-rootfs.sh"
target_arch = "x86_64"
"#,
    );
    write_case_file(
        root.path(),
        "nixos",
        "build-rootfs.sh",
        "#!/bin/sh\nexit 0\n",
    );
    let app = qemu_fixture(root.path(), "nixos");

    let error = prepare_qemu_app_case(root.path(), &target_dir(root.path()), &app, "x86_64")
        .await
        .unwrap_err()
        .to_string();

    assert!(
        error.contains("did not publish"),
        "unexpected error: {error}"
    );
}

#[test]
fn app_owned_rootfs_rejects_target_arch_mismatch_before_builder_runs() {
    let root = tempdir().unwrap();
    write_test_image_config(root.path());
    let builder_marker = root.path().join("builder-ran");
    write_case_file(
        root.path(),
        "nixos",
        "qemu-x86_64.toml",
        r#"args = [
  "-drive",
  "id=disk0,if=none,format=raw,file=${workspace}/.tgos-images/rootfs-x86_64-nixos.img/rootfs-x86_64-nixos.img",
]
uefi = true
to_bin = true
fail_regex = []

[rootfs_preparation]
mode = "app-owned"
builder = "build-rootfs.sh"
target_arch = "aarch64"
"#,
    );
    write_case_file(
        root.path(),
        "nixos",
        "build-rootfs.sh",
        &format!("#!/bin/sh\ntouch '{}'\n", builder_marker.display()),
    );
    let error = catalog(root.path())
        .err()
        .expect("mismatched builder must fail planning")
        .to_string();

    assert!(
        error.contains("targets aarch64"),
        "unexpected error: {error}"
    );
    assert!(!builder_marker.exists());
}

#[test]
fn qemu_config_selection_rejects_variant_only_default() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "codex-cli",
        "qemu-x86_64-codex-help.toml",
        "args = []\n",
    );
    let error = crate::starry::app::selection::select_qemu(
        root.path(),
        &ArgsAppQemu {
            test_case: Some("codex-cli".to_owned()),
            arch: Some("x86_64".to_owned()),
            ..Default::default()
        },
    )
    .err()
    .expect("no default config")
    .to_string();

    assert!(error.contains("qemu-x86_64.toml"));
}

#[test]
fn qemu_case_fields_load_grouped_commands_and_subcases() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "qemu/sqlite",
        "qemu-x86_64.toml",
        "args = []\nuefi = false\nto_bin = true\nfail_regex = []\ntest_commands = \
         [\"/usr/bin/app-sqlite\", \"/usr/bin/app-sqlite-deep\"]\n",
    );
    write_case_file(
        root.path(),
        "qemu/sqlite/app-sqlite/c",
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.20)\n",
    );
    write_case_file(
        root.path(),
        "qemu/sqlite/app-sqlite-deep/c",
        "CMakeLists.txt",
        "cmake_minimum_required(VERSION 3.20)\n",
    );
    let app = qemu_fixture(root.path(), "qemu/sqlite");
    let qemu_config = app.case_dir.join("qemu-x86_64.toml");

    let fields =
        load_qemu_app_case_fields(root.path(), &target_dir(root.path()), &app, &qemu_config)
            .unwrap();

    assert_eq!(
        fields.test_case.test_commands,
        vec!["/usr/bin/app-sqlite", "/usr/bin/app-sqlite-deep"]
    );
    assert_eq!(fields.test_case.subcases.len(), 2);
}

#[test]
fn default_rootfs_preparation_reads_min_free_mib() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "doom",
        "qemu-x86_64.toml",
        "args = []\nuefi = true\nto_bin = true\nfail_regex = \
         []\n\n[rootfs_preparation]\nmin_free_mib = 256\n",
    );
    let app = qemu_fixture(root.path(), "doom");
    let config = root.path().join("apps/starry/doom/qemu-x86_64.toml");

    let preparation = qemu_app_rootfs_preparation(&app.case_dir, &config).unwrap();

    assert_eq!(
        preparation,
        RootfsPreparation::Default(DefaultRootfsPreparation { min_free_mib: 256 })
    );
}

#[test]
fn default_rootfs_preparation_defaults_min_free_mib() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "doom",
        "qemu-x86_64.toml",
        "args = []\nuefi = true\nto_bin = true\nfail_regex = []\n",
    );
    let app = qemu_fixture(root.path(), "doom");
    let config = root.path().join("apps/starry/doom/qemu-x86_64.toml");

    let preparation = qemu_app_rootfs_preparation(&app.case_dir, &config).unwrap();

    match preparation {
        RootfsPreparation::Default(config) => {
            assert_eq!(config.min_free_mib, DEFAULT_ROOTFS_MIN_FREE_MIB);
        }
        other => panic!("unexpected rootfs preparation: {other:?}"),
    }
}

#[test]
fn app_owned_rootfs_preparation_rejects_min_free_mib() {
    let root = tempdir().unwrap();
    write_case_file(
        root.path(),
        "doom",
        "qemu-x86_64.toml",
        "args = []\nuefi = true\nto_bin = true\nfail_regex = []\n\n[rootfs_preparation]\nmode = \
         \"app-owned\"\nbuilder = \"build-rootfs.sh\"\ntarget_arch = \"x86_64\"\nmin_free_mib = \
         256\n",
    );
    let app = qemu_fixture(root.path(), "doom");
    let config = root.path().join("apps/starry/doom/qemu-x86_64.toml");

    let error = qemu_app_rootfs_preparation(&app.case_dir, &config)
        .unwrap_err()
        .to_string();

    assert!(error.contains("min_free_mib"), "unexpected error: {error}");
}

fn qemu_fixture(root: &Path, id: &str) -> StarryAppCase {
    StarryAppCase {
        name: id.to_owned(),
        case_dir: root.join("apps/starry").join(id),
        prebuild_path: None,
    }
}
