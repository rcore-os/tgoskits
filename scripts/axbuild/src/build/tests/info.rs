use super::*;
use crate::build::info::{
    package_enables_feature, package_enables_mmu, package_enables_mmu_with_defaults,
    package_mmu_enabled, toolchain_rustflags, toolchain_rustflags_for_mmu,
};

fn prepare_rustflags_cargo(
    info: CommonConfig,
    std_build: bool,
    metadata: &cargo_metadata::Metadata,
    axbuild_dir: &std::path::Path,
) -> Cargo {
    if std_build {
        into_prepared_std_cargo_config_with_metadata(
            info,
            "arceos-helloworld",
            "aarch64-unknown-none-softfloat",
            metadata,
            axbuild_dir,
            default_runtime(),
        )
    } else {
        into_prepared_no_std_cargo_config_with_metadata(
            info,
            "arceos-helloworld",
            "aarch64-unknown-none-softfloat",
            metadata,
            BareKernelLinkMode::Pie,
            default_runtime(),
        )
    }
    .unwrap()
}

// Decode only the command-line layer, not a second implementation of Cargo's
// configuration merging. The std builder's file layer is checked separately.
fn inline_target_rustflags(cargo: &Cargo) -> Vec<String> {
    let target = std::path::Path::new(&cargo.target)
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap();
    cargo
        .args
        .windows(2)
        .filter(|pair| pair[0] == "--config")
        .find_map(|pair| {
            let table: toml::Table = toml::from_str(&pair[1]).unwrap();
            table
                .get("target")?
                .get(target)?
                .get("rustflags")
                .map(|flags| {
                    flags
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|flag| flag.as_str().unwrap().to_string())
                        .collect()
                })
        })
        .unwrap_or_default()
}

#[test]
fn build_config_rustflags_extend_std_and_no_std_defaults() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    let legacy = "features = []\nlog = 'Warn'\n[env]\nDWARF = '1'\n";
    let appended = concat!(
        "features = []\nlog = 'Warn'\n",
        "rustflags = ['--cfg', 'label=\"hello world\"', '-Ctarget-cpu=cortex-a76']\n",
        "[env]\nDWARF = '1'\n",
    );

    for std_build in [false, true] {
        for (source, expected) in [
            (legacy, vec![]),
            (
                appended,
                vec!["--cfg", "label=\"hello world\"", "-Ctarget-cpu=cortex-a76"],
            ),
        ] {
            let config: crate::arceos::build::ArceosConfig =
                parse_build_config(Path::new("flags.toml"), source).unwrap();
            let cargo = prepare_rustflags_cargo(config.common, std_build, &metadata, root.path());
            let inline = inline_target_rustflags(&cargo);
            let defaults = if std_build {
                let source = fs::read_to_string(cargo.extra_config.as_ref().unwrap()).unwrap();
                let config: toml::Table = toml::from_str(&source).unwrap();
                let target = &config["target"]["aarch64-unknown-linux-musl"];
                assert!(target["linker"].as_str().unwrap().ends_with(".sh"));
                // Cargo merges this file array with the command-line array.
                assert_eq!(
                    inline,
                    ["-Clink-args=-Tlinker.x"]
                        .into_iter()
                        .chain(expected)
                        .collect::<Vec<_>>()
                );
                target["rustflags"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|flag| flag.as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            } else {
                assert!(
                    inline
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .ends_with(&expected)
                );
                assert!(inline.contains(&"-Crelocation-model=pic".to_string()));
                assert!(inline.contains(&"-Clink-args=-Tlinker.x".to_string()));
                assert!(inline.contains(&"-Cllvm-args=--max-store-memcpy=16".to_string()));
                inline
            };
            for flag in [
                "-Zstack-protector=strong",
                "-Cdebuginfo=2",
                "-Cstrip=none",
                "-Cforce-frame-pointers=yes",
            ] {
                assert!(defaults.iter().any(|value| value == flag), "missing {flag}");
            }
            assert!(!cargo.env.contains_key("RUSTFLAGS"));
            assert!(!cargo.env.contains_key("CARGO_ENCODED_RUSTFLAGS"));
            assert!(cargo.features.is_empty());
        }
    }
}

#[test]
fn build_config_rustflags_extend_only_the_active_environment_source() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    for std_build in [false, true] {
        for encoded in [false, true] {
            let config: crate::arceos::config::ArceosConfig = parse_build_config(
                Path::new("flags.toml"),
                concat!(
                    "features = []\nlog = 'Warn'\n",
                    "rustflags = ['--cfg', 'label=\"hello world\"']\n",
                    "[env]\nRUSTFLAGS = '-Copt-level=1'\nDWARF = '1'\n",
                ),
            )
            .unwrap();
            let mut info = config.common;
            if encoded {
                info.env
                    .insert("CARGO_ENCODED_RUSTFLAGS".into(), "--cfg\x1fexisting".into());
            }
            let cargo = prepare_rustflags_cargo(info, std_build, &metadata, root.path());
            let expected = if encoded {
                "--cfg\x1fexisting"
            } else {
                "-Copt-level=1"
            };
            let expected = if std_build {
                format!("{expected}\x1f-Clink-args=-Tlinker.x")
            } else {
                expected.to_string()
            };
            assert_eq!(
                cargo.env.get("CARGO_ENCODED_RUSTFLAGS").unwrap(),
                &format!("{expected}\x1f--cfg\x1flabel=\"hello world\"")
            );
            assert_eq!(cargo.env.contains_key("RUSTFLAGS"), encoded);
            assert!(
                !inline_target_rustflags(&cargo)
                    .iter()
                    .any(|flag| flag == "--cfg")
            );
        }
    }
}

#[test]
fn arceos_default_features_forward_smp_to_ax_atomic() {
    let metadata = repo_metadata();

    assert!(
        package_enables_feature(
            "arceos-helloworld",
            &metadata,
            &[],
            true,
            "ax-atomic",
            "smp",
        )
        .unwrap()
    );
    assert!(
        !package_enables_feature(
            "arceos-helloworld",
            &metadata,
            &[],
            true,
            "ax-atomic",
            "single-core",
        )
        .unwrap()
    );
}

#[test]
fn bare_riscv32_single_hart_build_injects_single_core_backend() {
    let metadata = repo_metadata();
    let info = CommonConfig {
        max_cpu_num: Some(1),
        ..CommonConfig::default()
    };
    let cargo = into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        info,
        "ax-hal",
        "riscv32imac-unknown-none-elf",
        &metadata,
        BareKernelLinkMode::Default,
        true,
        default_runtime(),
    )
    .unwrap();
    let flags = inline_target_rustflags(&cargo);
    assert!(
        flags
            .windows(2)
            .any(|pair| { pair == ["--cfg", "portable_atomic_unsafe_assume_single_core"] })
    );
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "portable_atomic_s_mode"])
    );
}

#[test]
fn bare_riscv32_multi_hart_requires_explicit_smp_backend() {
    let metadata = repo_metadata();
    for (package, features, expected) in [
        ("ax-alloc", vec![], "max_cpu_num=2"),
        (
            "ax-atomic",
            vec!["single-core".to_string()],
            "mutually exclusive",
        ),
    ] {
        let info = CommonConfig {
            features,
            max_cpu_num: Some(2),
            ..CommonConfig::default()
        };
        let error = into_prepared_no_std_cargo_config_with_metadata_and_defaults(
            info,
            package,
            "riscv32imac-unknown-none-elf",
            &metadata,
            BareKernelLinkMode::Default,
            true,
            default_runtime(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn std_riscv32_injects_smode_atomic_cfg_and_rejects_smp() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    let info = CommonConfig {
        max_cpu_num: Some(1),
        ..CommonConfig::default()
    };
    let cargo = into_prepared_std_cargo_config_with_metadata(
        info,
        "arceos-test-suit",
        "riscv32imac-unknown-none-elf",
        &metadata,
        root.path(),
        default_runtime(),
    )
    .unwrap();
    let flags = inline_target_rustflags(&cargo);
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "ax_atomic_riscv32_smode"]),
        "missing riscv32 S-mode atomic cfg: {flags:?}"
    );

    let multi_hart = CommonConfig {
        max_cpu_num: Some(2),
        ..CommonConfig::default()
    };
    let error = into_prepared_std_cargo_config_with_metadata(
        multi_hart,
        "arceos-test-suit",
        "riscv32imac-unknown-none-elf",
        &metadata,
        root.path(),
        default_runtime(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("max_cpu_num must be 1"), "{error}");

    let smp = CommonConfig {
        max_cpu_num: Some(1),
        features: vec!["smp".to_string()],
        ..CommonConfig::default()
    };
    let error = into_prepared_std_cargo_config_with_metadata(
        smp,
        "arceos-test-suit",
        "riscv32imac-unknown-none-elf",
        &metadata,
        root.path(),
        default_runtime(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("remove SMP feature"), "{error}");

    let indirect_smp = CommonConfig {
        max_cpu_num: Some(1),
        ..CommonConfig::default()
    };
    let error = into_prepared_std_cargo_config_with_metadata(
        indirect_smp,
        "arceos-helloworld",
        "riscv32imac-unknown-none-elf",
        &metadata,
        root.path(),
        default_runtime(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("remove SMP feature"), "{error}");
}

#[test]
fn riscv32_atomic_cfgs_follow_active_environment_rustflags() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    let env =
        std::collections::BTreeMap::from([("RUSTFLAGS".to_string(), "-Cdebuginfo=1".to_string())]);
    let std_info = CommonConfig {
        max_cpu_num: Some(1),
        env: env.clone(),
        ..CommonConfig::default()
    };
    let cargo = into_prepared_std_cargo_config_with_metadata(
        std_info,
        "arceos-test-suit",
        "riscv32imac-unknown-none-elf",
        &metadata,
        root.path(),
        default_runtime(),
    )
    .unwrap();
    let encoded = cargo
        .env
        .get("CARGO_ENCODED_RUSTFLAGS")
        .expect("environment rustflags must remain the active source");
    let flags = encoded.split('\x1f').collect::<Vec<_>>();
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "ax_atomic_riscv32_smode"]),
        "missing riscv32 S-mode atomic cfg in active rustflags: {flags:?}"
    );
    assert!(!cargo.env.contains_key("RUSTFLAGS"));

    let bare_info = CommonConfig {
        max_cpu_num: Some(1),
        env,
        ..CommonConfig::default()
    };
    let cargo = into_prepared_no_std_cargo_config_with_metadata(
        bare_info,
        "ax-hal",
        "riscv32imac-unknown-none-elf",
        &metadata,
        BareKernelLinkMode::Default,
        default_runtime(),
    )
    .unwrap();
    let encoded = cargo
        .env
        .get("CARGO_ENCODED_RUSTFLAGS")
        .expect("environment rustflags must remain the active source");
    let flags = encoded.split('\x1f').collect::<Vec<_>>();
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "portable_atomic_unsafe_assume_single_core"]),
        "missing single-core atomic cfg in active rustflags: {flags:?}"
    );
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "portable_atomic_s_mode"]),
        "missing S-mode atomic cfg in active rustflags: {flags:?}"
    );
    assert!(!cargo.env.contains_key("RUSTFLAGS"));
}

#[test]
fn bare_riscv32_multi_hart_accepts_forwarded_smp_backend() {
    let metadata = repo_metadata();
    let info = CommonConfig {
        features: vec!["smp".to_string()],
        max_cpu_num: Some(2),
        ..CommonConfig::default()
    };
    let cargo = into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        info,
        "ax-hal",
        "riscv32imac-unknown-none-elf",
        &metadata,
        BareKernelLinkMode::Default,
        true,
        default_runtime(),
    )
    .unwrap();
    let flags = inline_target_rustflags(&cargo);
    assert!(!flags.iter().any(|flag| {
        flag == "portable_atomic_unsafe_assume_single_core" || flag == "portable_atomic_s_mode"
    }));
}

#[test]
fn native_64_bit_targets_do_not_inject_atomic_backend_cfgs() {
    let metadata = repo_metadata();
    let info = CommonConfig {
        max_cpu_num: Some(4),
        ..CommonConfig::default()
    };
    let cargo = into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        info,
        "ax-hal",
        "aarch64-unknown-none-softfloat",
        &metadata,
        BareKernelLinkMode::Default,
        true,
        default_runtime(),
    )
    .unwrap();
    let flags = inline_target_rustflags(&cargo);
    assert!(!flags.iter().any(|flag| {
        flag == "portable_atomic_unsafe_assume_single_core" || flag == "portable_atomic_s_mode"
    }));
}

#[test]
fn duplicate_mmu_capabilities_add_only_one_stack_protector_rustflag() {
    let flags = toolchain_rustflags_for_mmu(&HashMap::new(), true);

    assert_eq!(
        flags
            .iter()
            .filter(|flag| flag.as_str() == "-Zstack-protector=strong")
            .count(),
        1
    );
}

#[test]
fn package_metadata_resolves_mmu_capability_through_defaults_and_aliases() {
    let metadata = repo_metadata();

    for package in ["arceos-helloworld", "starryos", "axvisor"] {
        assert!(
            package_enables_mmu(package, &metadata, &[]).unwrap(),
            "{package} must resolve a paging-enabled dependency"
        );
    }
    assert!(package_enables_mmu("ax-runtime", &metadata, &["paging".into()]).unwrap());
    assert!(package_enables_mmu("ax-libc", &metadata, &["paging".into()]).unwrap());
    assert!(package_enables_mmu("ax-std", &metadata, &["dns".into()]).unwrap());
    assert!(package_enables_mmu("ax-runtime", &metadata, &["vmap-task-stack".into()]).unwrap());
    assert!(!package_enables_mmu("ax-hal", &metadata, &["uspace".into()]).unwrap());
    assert!(!package_enables_mmu("ax-runtime", &metadata, &[]).unwrap());
    assert!(package_enables_mmu_with_defaults("arceos-helloworld", &metadata, &[], true,).unwrap());
    assert!(
        !package_enables_mmu_with_defaults("arceos-helloworld", &metadata, &[], false,).unwrap()
    );
}

#[test]
fn package_mmu_detection_does_not_mutate_feature_selection() {
    let metadata = repo_metadata();

    let libc = CommonConfig {
        features: vec!["fs".to_string()],
        ..CommonConfig::default()
    };
    assert!(package_mmu_enabled("ax-libc", &metadata, &libc.features, true).unwrap());
    assert_eq!(libc.features, vec!["fs".to_string()]);

    let app = CommonConfig::default();
    assert!(package_mmu_enabled("arceos-helloworld", &metadata, &app.features, true).unwrap());
    assert!(app.features.is_empty());

    assert!(!package_mmu_enabled("arceos-helloworld", &metadata, &app.features, false,).unwrap());
}

#[test]
fn package_mmu_rustflags_follow_metadata_without_injecting_features() {
    let metadata = repo_metadata();
    let cargo = into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        CommonConfig::default(),
        "arceos-helloworld",
        "x86_64-unknown-none",
        &metadata,
        BareKernelLinkMode::Default,
        true,
        default_runtime(),
    )
    .unwrap();
    assert!(cargo.features.is_empty());
    assert!(cargo.args.join("\n").contains("-Zstack-protector=strong"));

    let cargo = into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        CommonConfig::default(),
        "arceos-helloworld",
        "x86_64-unknown-none",
        &metadata,
        BareKernelLinkMode::Default,
        false,
        default_runtime(),
    )
    .unwrap();
    assert!(!cargo.args.join("\n").contains("-Zstack-protector=strong"));
}

#[test]
fn axlibc_paging_alias_is_normalized_before_cargo_feature_resolution() {
    let metadata = repo_metadata();
    let app = CommonConfig {
        features: vec!["axlibc/paging".to_string()],
        ..CommonConfig::default()
    };

    let cargo = into_prepared_no_std_cargo_config_with_metadata(
        app,
        "arceos-helloworld",
        "x86_64-unknown-none",
        &metadata,
        BareKernelLinkMode::Default,
        default_runtime(),
    )
    .unwrap();

    assert_eq!(cargo.features, vec!["ax-std/paging".to_string()]);
}

#[test]
fn toolchain_rustflags_preserves_debug_and_backtrace_env() {
    let env = HashMap::from([("DWARF".to_string(), "1".to_string())]);

    assert_eq!(
        toolchain_rustflags(&env),
        vec![
            "-Cdebuginfo=2".to_string(),
            "-Cstrip=none".to_string(),
            "-Cforce-frame-pointers=yes".to_string(),
        ]
    );
}

#[test]
fn appended_rustflags_preserve_quoted_inline_target_contract() {
    let mut cargo = Cargo {
        target: "x86_64-unknown-none".into(),
        args: vec![
            "--config".into(),
            concat!(
                "target.'x86_64-unknown-none'.rustflags=[",
                "\"-Crelocation-model=pic\", ",
                "\"-Clink-args=-Tlinker.x\"",
                "]"
            )
            .into(),
        ],
        ..Cargo::default()
    };

    append_cargo_rustflags(&mut cargo, &["-Cdebuginfo=2"]);

    let rendered = cargo.args.join("\n");
    assert!(rendered.contains("-Clink-args=-Tlinker.x"));
    assert!(rendered.contains("-Cdebuginfo=2"));
    assert!(
        !cargo.env.contains_key("CARGO_ENCODED_RUSTFLAGS"),
        "encoded rustflags would shadow the quoted target linker contract"
    );
}

#[test]
fn appended_rustflags_preserve_plain_rustflags_source() {
    let mut cargo = Cargo {
        target: "x86_64-unknown-none".into(),
        env: [("RUSTFLAGS".into(), "-Cdebuginfo=1 -Cstrip=none".into())].into(),
        ..Cargo::default()
    };

    append_cargo_rustflags(&mut cargo, &["-Cforce-frame-pointers=yes"]);

    assert_eq!(
        cargo.env.get("CARGO_ENCODED_RUSTFLAGS").map(String::as_str),
        Some("-Cdebuginfo=1\x1f-Cstrip=none\x1f-Cforce-frame-pointers=yes")
    );
    assert!(!cargo.env.contains_key("RUSTFLAGS"));
}

#[test]
fn appended_build_rustflags_preserve_cargo_build_env_source() {
    let mut cargo = Cargo {
        target: "x86_64-unknown-none".into(),
        env: [("CARGO_BUILD_RUSTFLAGS".into(), "-Cdebuginfo=1".into())].into(),
        ..Cargo::default()
    };

    append_cargo_rustflags(&mut cargo, &["-Cforce-frame-pointers=yes"]);

    assert_eq!(
        cargo.env.get("CARGO_BUILD_RUSTFLAGS").map(String::as_str),
        Some("-Cdebuginfo=1 -Cforce-frame-pointers=yes")
    );
    assert!(
        !cargo.args.join("\n").contains("target."),
        "a target rustflags source would shadow build.rustflags"
    );
}

#[test]
fn appended_rustflags_preserve_target_environment_source() {
    let mut cargo = Cargo {
        target: "x86_64-unknown-none".into(),
        env: [(
            "CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS".into(),
            "-Crelocation-model=pic".into(),
        )]
        .into(),
        ..Cargo::default()
    };

    append_cargo_rustflags(&mut cargo, &["-Cdebuginfo=2"]);

    assert_eq!(
        cargo
            .env
            .get("CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS")
            .map(String::as_str),
        Some("-Crelocation-model=pic -Cdebuginfo=2")
    );
    assert!(cargo.args.is_empty());
}

#[test]
fn appended_rustflags_keep_space_containing_arguments_intact() {
    let mut cargo = Cargo {
        target: "x86_64-unknown-none".into(),
        env: [(
            "CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS".into(),
            "-Crelocation-model=pic".into(),
        )]
        .into(),
        ..Cargo::default()
    };

    append_cargo_rustflags(&mut cargo, &["-Clink-args=-u _head"]);

    assert_eq!(
        cargo
            .env
            .get("CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS")
            .map(String::as_str),
        Some("-Crelocation-model=pic")
    );
    assert!(
        cargo.args.contains(
            &concat!(
                "target.\"x86_64-unknown-none\".rustflags=[",
                "\"-Clink-args=-u _head\"",
                "]"
            )
            .to_string()
        )
    );
}

#[test]
fn appended_rustflags_deduplicate_only_the_complete_sequence() {
    let mut cargo = Cargo {
        target: "x86_64-unknown-none".into(),
        env: [("CARGO_ENCODED_RUSTFLAGS".into(), "--cfg\x1fother".into())].into(),
        ..Cargo::default()
    };

    append_cargo_rustflags(&mut cargo, &["--cfg", "axtest"]);
    append_cargo_rustflags(&mut cargo, &["--cfg", "axtest"]);

    assert_eq!(
        cargo.env.get("CARGO_ENCODED_RUSTFLAGS").map(String::as_str),
        Some("--cfg\x1fother\x1f--cfg\x1faxtest")
    );
}

#[test]
fn build_info_rejects_uspace_and_tls_register_modes_before_cargo() {
    for features in [
        vec!["uspace".to_string(), "tls".to_string()],
        vec!["ax-std/uspace".to_string(), "ax-std/tls".to_string()],
    ] {
        let info = CommonConfig {
            features,
            ..CommonConfig::default()
        };

        let error = validate_features(&info).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("incompatible CPU-local register")
        );
    }
}
