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

fn inline_config_rustflags(cargo: &ostool::build::config::Cargo) -> Vec<String> {
    fn collect(value: &toml::Value, flags: &mut Vec<String>) {
        match value {
            toml::Value::Table(table) => {
                for (key, value) in table {
                    if key == "rustflags" {
                        match value {
                            toml::Value::Array(values) => flags.extend(
                                values
                                    .iter()
                                    .filter_map(|value| value.as_str().map(str::to_owned)),
                            ),
                            toml::Value::String(value) => {
                                flags.extend(value.split_whitespace().map(str::to_owned))
                            }
                            _ => {}
                        }
                    } else {
                        collect(value, flags);
                    }
                }
            }
            toml::Value::Array(values) => {
                for value in values {
                    collect(value, flags);
                }
            }
            _ => {}
        }
    }

    let mut flags = Vec::new();
    let mut index = 0;
    while index < cargo.args.len() {
        let value = if cargo.args[index] == "--config" {
            index += 1;
            cargo.args.get(index).map(String::as_str)
        } else {
            cargo.args[index].strip_prefix("--config=")
        };
        if let Some(value) = value
            && let Ok(table) = toml::from_str::<toml::Value>(value)
        {
            collect(&table, &mut flags);
        }
        index += 1;
    }
    flags
}

fn cfg_values<'a>(flags: &'a [String], prefix: &str) -> Vec<&'a str> {
    flags
        .windows(2)
        .filter(|pair| pair[0] == "--cfg")
        .map(|pair| pair[1].as_str())
        .filter(|flag| flag.starts_with(prefix))
        .collect()
}

#[test]
fn riscv32_preset_final_image_avoids_smp_and_keeps_atomic_cfgs() {
    let workspace = WorkspaceContext::discover(None).unwrap();
    let metadata = workspace.metadata();
    let scratch = tempdir().unwrap();
    let input = scratch.path().join("build.toml");
    let preset = crate::arceos::config::presets::find_preset("qemu-riscv32")
        .unwrap()
        .materialize();
    let mut request = arceos_request(
        &input,
        preset.package.as_deref().unwrap(),
        "riscv32",
        "riscv32imac-unknown-none-elf",
    );
    request.config = preset;
    request.target = "riscv32imac-unknown-none-elf".into();

    let (cargo, files) = resolve_cargo_config(&request, &workspace).unwrap();
    assert_eq!(cargo.package, "axplat-dyn-arceos");
    assert_eq!(cargo.bin.as_deref(), Some("arceos"));
    assert!(cargo.args.iter().any(|arg| arg == "--no-default-features"));
    assert!(
        cargo
            .features
            .iter()
            .all(|feature| feature.rsplit('/').next() != Some("smp")),
        "{:?}",
        cargo.features
    );
    crate::build::validate_final_cargo_atomic_smp(
        &request.target,
        &request.config.common,
        metadata,
        &cargo,
    )
    .unwrap();
    assert!(
        files
            .contents(std::path::Path::new(cargo.extra_config.as_deref().unwrap()))
            .is_some(),
        "std build must resolve its generated Cargo configuration"
    );

    let flags = inline_config_rustflags(&cargo);
    assert_eq!(
        cfg_values(&flags, "ax_riscv_privilege="),
        ["ax_riscv_privilege=\"s\""]
    );
    assert_eq!(
        cfg_values(&flags, "ax_atomic_mode="),
        ["ax_atomic_mode=\"arceos_rv32_musl_s_single\""]
    );

    let mut smp = cargo.clone();
    smp.features.push("smp".into());
    let error = crate::build::validate_final_cargo_atomic_smp(
        &request.target,
        &request.config.common,
        metadata,
        &smp,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("SMP"), "{error}");
}
