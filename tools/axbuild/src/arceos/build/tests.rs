use std::fs;

use tempfile::tempdir;

use super::{APP_RUNNER, PLATFORM, resolve_app_c_dir, resolve_cargo_config};
use crate::context::{WorkspaceContext, test_support::arceos_request};

#[test]
fn app_c_build_config_rejects_missing_source_dir() {
    let root = tempdir().unwrap();
    let missing = root.path().join("missing");
    let err = resolve_app_c_dir(&missing).unwrap_err();

    assert!(
        err.to_string().contains("app-c source directory"),
        "{err:#}"
    );
}

#[test]
fn app_c_build_config_rejects_source_dir_without_c_files() {
    let root = tempdir().unwrap();
    let source_dir = root.path().join("c");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("main.rs"), "fn main() {}\n").unwrap();
    let err = resolve_app_c_dir(&source_dir).unwrap_err();

    assert!(
        err.to_string()
            .contains("must contain at least one direct .c file"),
        "{err:#}"
    );
}

#[test]
fn app_c_source_dir_must_be_absolute() {
    let err = resolve_app_c_dir(std::path::Path::new("apps/arceos/example/c")).unwrap_err();

    assert!(err.to_string().contains("must be absolute"), "{err:#}");
}

#[test]
fn resolved_application_selects_the_entry_and_forwards_features() {
    let workspace = WorkspaceContext::discover(None).unwrap();
    let scratch = tempdir().unwrap();
    let input = scratch.path().join("build.toml");
    let cases: [(_, _, _, &[&str], &[&str]); 5] = [
        (
            "arceos-helloworld",
            PLATFORM,
            "arceos",
            &["boot-splash"],
            &["arceos-helloworld/boot-splash", "axplat-dyn/boot-display"],
        ),
        (
            "arceos-helloworld",
            PLATFORM,
            "arceos",
            &["ax-std/boot-splash"],
            &["arceos-helloworld/boot-splash", "axplat-dyn/boot-display"],
        ),
        (
            "arceos-shell",
            APP_RUNNER,
            APP_RUNNER,
            &["local-terminal", "ax-std/efi-handoff", "smp"],
            &[
                "arceos-shell/local-terminal",
                "axplat-dyn/boot-display",
                "axplat-dyn/efi",
                "axplat-dyn/efi-handoff",
                "ax-std/efi-handoff",
                "ax-std/smp",
            ],
        ),
        (
            "arceos-shell",
            APP_RUNNER,
            APP_RUNNER,
            &["arceos-shell/local-terminal"],
            &["arceos-shell/local-terminal", "axplat-dyn/boot-display"],
        ),
        (
            "arceos-axtest-sg2002-usb-msc",
            APP_RUNNER,
            APP_RUNNER,
            &[
                "axplat-dyn/thead-mae",
                "ax-driver/serial",
                "ax-driver/sg2002-dwc2",
            ],
            &[
                "axplat-dyn/thead-mae",
                "ax-driver/serial",
                "ax-driver/sg2002-dwc2",
            ],
        ),
    ];
    for (app, entry, bin, requested, retained) in cases {
        let mut request = arceos_request(&input, app, "riscv64", "riscv64gc-unknown-none-elf");
        request.config.common.features =
            requested.iter().map(|feature| (*feature).into()).collect();
        request.config.common.no_default_features = true;

        let (cargo, _) = resolve_cargo_config(&request, &workspace).unwrap();

        assert_eq!(cargo.package, entry);
        assert_eq!(cargo.bin.as_deref(), Some(bin));
        assert_eq!(
            cargo
                .features
                .iter()
                .map(String::as_str)
                .filter(|feature| feature.starts_with("app-"))
                .collect::<Vec<_>>(),
            [format!("app-{app}").as_str()],
        );
        assert_eq!(
            cargo
                .args
                .iter()
                .filter(|arg| *arg == "--no-default-features")
                .count(),
            1,
        );
        for feature in retained {
            assert!(
                cargo
                    .features
                    .iter()
                    .any(|actual| actual.as_str() == *feature),
                "missing feature {feature} for {app}: {:?}",
                cargo.features,
            );
        }
    }
}
