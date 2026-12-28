use std::fs;

use tempfile::tempdir;

use super::{ArceosConfig, CommonConfig, resolve_app_c_dir, resolve_cargo_config};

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
fn resolved_platform_application_adds_boot_display_without_losing_app_features() {
    let workspace = crate::context::WorkspaceContext::discover(None).unwrap();
    for (requested, retained) in [
        ("boot-splash", "arceos-helloworld/boot-splash"),
        ("local-terminal", "arceos-helloworld/local-terminal"),
        ("ax-std/boot-splash", "arceos-helloworld/boot-splash"),
        (
            "arceos-helloworld/local-terminal",
            "arceos-helloworld/local-terminal",
        ),
    ] {
        let common = CommonConfig {
            target: Some("x86_64-unknown-none".to_owned()),
            features: vec![requested.to_owned()],
            ..CommonConfig::default()
        };
        let runtime_env = ax_config::RuntimeEnv::default();
        let runtime =
            ax_config::resolve_runtime(common.max_cpu_num, common.runtime.clone(), &runtime_env)
                .unwrap();
        let request = crate::context::ResolvedBuildRequest {
            package: "arceos-helloworld".to_owned(),
            arch: "x86_64".to_owned(),
            target: "x86_64-unknown-none".to_owned(),
            smp: None,
            debug: false,
            source: crate::build::ConfigSource::Custom,
            config: ArceosConfig {
                package: Some("arceos-helloworld".to_owned()),
                common,
                ..ArceosConfig::default()
            },
            runtime,
            runtime_env,
            environment_features: Vec::new(),
            qemu_config: None,
            uboot_config: None,
        };

        let (cargo, _) = resolve_cargo_config(&request, &workspace).unwrap();

        assert_eq!(cargo.package, super::PLATFORM);
        assert_eq!(cargo.bin.as_deref(), Some("arceos"));
        assert!(cargo.features.iter().any(|feature| feature == retained));
        assert!(
            cargo
                .features
                .iter()
                .any(|feature| feature == "axplat-dyn/boot-display"),
            "missing platform display feature for {requested}: {:?}",
            cargo.features
        );
    }
}
