use super::*;
use crate::build::info::{
    AtomicBuildScope, AtomicMode, mapped_atomic_mode, package_enables_feature, package_enables_mmu,
    package_enables_mmu_with_defaults, package_mmu_enabled, toolchain_rustflags,
    toolchain_rustflags_for_mmu,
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

fn qemu_image() -> Cargo {
    Cargo {
        package: "arceos-test-suit".into(),
        features: Vec::new(),
        args: vec!["--no-default-features".into()],
        ..Cargo::default()
    }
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

fn target_rustflags_from_config(cargo: &Cargo) -> Vec<String> {
    let target = std::path::Path::new(&cargo.target)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&cargo.target);
    let mut flags = Vec::new();
    if let Some(path) = &cargo.extra_config
        && let Ok(source) = fs::read_to_string(path)
        && let Ok(table) = toml::from_str::<toml::Table>(&source)
        && let Some(values) = table
            .get("target")
            .and_then(|targets| targets.get(target))
            .and_then(|target| target.get("rustflags"))
            .and_then(toml::Value::as_array)
    {
        flags.extend(
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned)),
        );
    }
    flags.extend(inline_target_rustflags(cargo));
    flags
}

fn effective_rustflags(cargo: &Cargo) -> Vec<String> {
    if let Some(value) = cargo.env.get("CARGO_ENCODED_RUSTFLAGS") {
        return value
            .split('\x1f')
            .filter(|flag| !flag.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if let Some(value) = cargo
        .env
        .get("RUSTFLAGS")
        .or_else(|| cargo.env.get("CARGO_BUILD_RUSTFLAGS"))
    {
        return value.split_whitespace().map(str::to_owned).collect();
    }
    let target_key = std::path::Path::new(&cargo.target)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&cargo.target);
    let target_env = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        target_key
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect::<String>()
    );
    if let Some(value) = cargo.env.get(&target_env) {
        return value.split_whitespace().map(str::to_owned).collect();
    }
    target_rustflags_from_config(cargo)
}

fn image_cfgs<'a>(flags: &'a [String], prefix: &str) -> Vec<&'a str> {
    flags
        .windows(2)
        .filter(|pair| pair[0] == "--cfg")
        .map(|pair| pair[1].as_str())
        .filter(|flag| flag.starts_with(prefix))
        .collect()
}

fn prepare_bare_atomic(
    info: CommonConfig,
    package: &str,
    target: &str,
    metadata: &cargo_metadata::Metadata,
) -> anyhow::Result<Cargo> {
    into_prepared_no_std_cargo_config_with_metadata_and_defaults(
        info,
        package,
        target,
        metadata,
        BareKernelLinkMode::Default,
        true,
        default_runtime(),
    )
}

fn prepare_std_atomic(
    info: CommonConfig,
    package: &str,
    target: &str,
    metadata: &cargo_metadata::Metadata,
    axbuild_dir: &std::path::Path,
) -> anyhow::Result<Cargo> {
    into_prepared_std_cargo_config_with_metadata(
        info,
        package,
        target,
        metadata,
        axbuild_dir,
        default_runtime(),
    )
}

#[test]
fn atomic_mode_selection_covers_final_image_matrix() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    let cases = [
        (
            false,
            "someboot",
            "riscv32imac-unknown-none-elf",
            Some(1),
            Some(RiscvPrivilege::Supervisor),
            vec![],
            Some("s"),
            Some("bare_s_single"),
        ),
        (
            false,
            "someboot",
            "riscv64gc-unknown-none-elf",
            Some(4),
            None,
            vec![],
            None,
            None,
        ),
        (
            false,
            "someboot",
            "riscv64gc-unknown-none-elf",
            Some(4),
            Some(RiscvPrivilege::Supervisor),
            vec![],
            Some("s"),
            None,
        ),
        (
            false,
            "someboot",
            "aarch64-unknown-none-softfloat",
            Some(4),
            None,
            vec![],
            None,
            None,
        ),
        (
            false,
            "someboot",
            "riscv32gc-unknown-linux-musl",
            Some(1),
            None,
            vec![],
            None,
            None,
        ),
        (
            true,
            "arceos-test-suit",
            "riscv32imac-unknown-none-elf",
            Some(1),
            Some(RiscvPrivilege::Supervisor),
            vec![],
            Some("s"),
            Some("arceos_rv32_musl_s_single"),
        ),
        (
            true,
            "arceos-test-suit",
            "riscv32gc-unknown-linux-musl",
            Some(1),
            None,
            vec![],
            None,
            None,
        ),
        (
            true,
            "arceos-test-suit",
            "riscv64gc-unknown-none-elf",
            None,
            None,
            vec![],
            None,
            None,
        ),
        (
            true,
            "arceos-test-suit",
            "riscv64gc-unknown-none-elf",
            None,
            Some(RiscvPrivilege::Supervisor),
            vec![],
            Some("s"),
            None,
        ),
    ];
    for (
        std_build,
        package,
        target,
        max_cpu_num,
        riscv_privilege,
        features,
        expected_privilege,
        expected_atomic,
    ) in cases
    {
        let info = CommonConfig {
            max_cpu_num,
            riscv_privilege,
            features,
            ..CommonConfig::default()
        };
        let cargo = if std_build {
            prepare_std_atomic(info, package, target, &metadata, root.path()).unwrap()
        } else {
            prepare_bare_atomic(info, package, target, &metadata).unwrap()
        };
        let flags = effective_rustflags(&cargo);
        let privilege_cfgs = image_cfgs(&flags, "ax_riscv_privilege=");
        let atomic_cfgs = image_cfgs(&flags, "ax_atomic_mode=");
        match expected_privilege {
            Some(privilege) => assert_eq!(
                privilege_cfgs,
                [format!("ax_riscv_privilege=\"{privilege}\"")],
                "{package} {target}: {flags:?}"
            ),
            None => assert!(privilege_cfgs.is_empty(), "{package} {target}: {flags:?}"),
        }
        match expected_atomic {
            Some(mode) => assert_eq!(
                atomic_cfgs,
                [format!("ax_atomic_mode=\"{mode}\"")],
                "{package} {target}: {flags:?}"
            ),
            None => assert!(atomic_cfgs.is_empty(), "{package} {target}: {flags:?}"),
        }
        assert_eq!(cargo.env.get("AX_TARGET"), Some(&target.to_string()));
        assert!(
            !cargo
                .features
                .iter()
                .any(|feature| feature.rsplit('/').next() == Some("smp")),
            "{package} {target} unexpectedly enabled SMP: {:?}",
            cargo.features
        );
    }
}

#[test]
fn atomic_mode_mapping_retains_t1_machine_contract() {
    let std_scope = AtomicBuildScope::ArceosStd {
        effective_target: "riscv32gc-unknown-linux-musl",
    };
    assert_eq!(
        mapped_atomic_mode(RiscvPrivilege::Supervisor, AtomicBuildScope::Bare),
        Some(AtomicMode::BareS)
    );
    assert_eq!(
        mapped_atomic_mode(RiscvPrivilege::Machine, AtomicBuildScope::Bare),
        Some(AtomicMode::BareM)
    );
    assert_eq!(AtomicMode::BareM.cfg_value(), "bare_m_single");
    assert_eq!(
        mapped_atomic_mode(RiscvPrivilege::Supervisor, std_scope),
        Some(AtomicMode::ArceosRv32MuslS)
    );
    assert_eq!(mapped_atomic_mode(RiscvPrivilege::Machine, std_scope), None);
}

#[test]
fn atomic_mode_rejects_missing_or_conflicting_configuration() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    let bare_cases = [
        (
            CommonConfig {
                max_cpu_num: Some(1),
                ..CommonConfig::default()
            },
            "someboot",
            "riscv32imac-unknown-none-elf",
            "riscv_privilege",
        ),
        (
            CommonConfig {
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "someboot",
            "riscv32imac-unknown-none-elf",
            "max_cpu_num = 1",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(2),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "someboot",
            "riscv32imac-unknown-none-elf",
            "single-hart kernels",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                features: vec!["ax-std/smp".into()],
                ..CommonConfig::default()
            },
            "arceos-helloworld",
            "riscv32imac-unknown-none-elf",
            "SMP",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                features: vec!["ax-std/smp".into()],
                ..CommonConfig::default()
            },
            "arceos-helloworld",
            "riscv32imac-unknown-none-elf",
            "SMP",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                ..CommonConfig::default()
            },
            "someboot",
            "thumbv6m-unknown-none-eabi",
            "no supported atomic backend",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(4),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "someboot",
            "aarch64-unknown-none-softfloat",
            "not a RISC-V kernel target",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Machine),
                ..CommonConfig::default()
            },
            "someboot",
            "riscv32imac-unknown-none-elf",
            "#3613",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(4),
                riscv_privilege: Some(RiscvPrivilege::Machine),
                ..CommonConfig::default()
            },
            "someboot",
            "riscv64gc-unknown-none-elf",
            "#3613",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "someboot",
            "riscv64gc-unknown-linux-musl",
            "hosted Linux/Android",
        ),
    ];
    for (info, package, target, expected) in bare_cases {
        let error = prepare_bare_atomic(info, package, target, &metadata)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }

    let std_cases = [
        (
            CommonConfig {
                max_cpu_num: Some(1),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv32imac-unknown-none-elf",
            "riscv_privilege",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Machine),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv32imac-unknown-none-elf",
            "machine-mode kernel image",
        ),
        (
            CommonConfig {
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv32imac-unknown-none-elf",
            "max_cpu_num = 1",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(2),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv32imac-unknown-none-elf",
            "single-hart kernels",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                features: vec!["ax-std/smp".into()],
                ..CommonConfig::default()
            },
            "arceos-helloworld",
            "riscv32imac-unknown-none-elf",
            "SMP",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                features: vec!["ax-std/smp".into()],
                ..CommonConfig::default()
            },
            "arceos-helloworld",
            "riscv32imac-unknown-none-elf",
            "SMP",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv32gc-unknown-linux-musl",
            "hosted Linux/Android",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv64gc-unknown-linux-musl",
            "hosted Linux/Android",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(4),
                riscv_privilege: Some(RiscvPrivilege::Supervisor),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "aarch64-unknown-none-softfloat",
            "not a RISC-V kernel target",
        ),
        (
            CommonConfig {
                max_cpu_num: Some(1),
                riscv_privilege: Some(RiscvPrivilege::Machine),
                ..CommonConfig::default()
            },
            "arceos-test-suit",
            "riscv64gc-unknown-none-elf",
            "#3613",
        ),
    ];
    for (info, package, target, expected) in std_cases {
        let error = prepare_std_atomic(info, package, target, &metadata, root.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }

    let cargo = prepare_bare_atomic(
        CommonConfig {
            max_cpu_num: Some(1),
            riscv_privilege: Some(RiscvPrivilege::Supervisor),
            no_default_features: true,
            ..CommonConfig::default()
        },
        "arceos-helloworld",
        "riscv32imac-unknown-none-elf",
        &metadata,
    )
    .unwrap();
    let flags = effective_rustflags(&cargo);
    assert_eq!(
        image_cfgs(&flags, "ax_riscv_privilege="),
        ["ax_riscv_privilege=\"s\""]
    );
    assert_eq!(
        image_cfgs(&flags, "ax_atomic_mode="),
        ["ax_atomic_mode=\"bare_s_single\""]
    );
}

#[test]
fn atomic_mode_rejects_manual_and_removed_rustflags() {
    let metadata = repo_metadata();
    let base = CommonConfig {
        max_cpu_num: Some(1),
        riscv_privilege: Some(RiscvPrivilege::Supervisor),
        ..CommonConfig::default()
    };
    for (info, expected) in [
        (
            CommonConfig {
                rustflags: vec!["--cfg".into(), "ax_atomic_mode=\"bare_s_single\"".into()],
                ..base.clone()
            },
            "manually",
        ),
        (
            CommonConfig {
                rustflags: vec!["--cfg".into(), "ax_riscv_privilege=\"s\"".into()],
                ..base.clone()
            },
            "manually",
        ),
        (
            CommonConfig {
                rustflags: vec!["--cfg".into(), "portable_atomic_s_mode".into()],
                ..base.clone()
            },
            "removed",
        ),
        (
            CommonConfig {
                env: std::collections::BTreeMap::from([(
                    "CARGO_ENCODED_RUSTFLAGS".into(),
                    "--cfg\x1fax_atomic_mode=\"bare_s_single\"".into(),
                )]),
                ..base.clone()
            },
            "manually",
        ),
        (
            CommonConfig {
                env: std::collections::BTreeMap::from([(
                    "RUSTFLAGS".into(),
                    "-Copt-level=1 --cfg ax_atomic_riscv32_smode".into(),
                )]),
                ..base.clone()
            },
            "removed",
        ),
    ] {
        let error =
            prepare_bare_atomic(info, "someboot", "riscv32imac-unknown-none-elf", &metadata)
                .unwrap_err()
                .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn atomic_mode_cfgs_follow_active_environment_rustflags() {
    let metadata = repo_metadata();
    let root = tempfile::tempdir().unwrap();
    let env =
        std::collections::BTreeMap::from([("RUSTFLAGS".to_string(), "-Cdebuginfo=1".to_string())]);
    let std_cargo = prepare_std_atomic(
        CommonConfig {
            max_cpu_num: Some(1),
            riscv_privilege: Some(RiscvPrivilege::Supervisor),
            env: env.clone(),
            ..CommonConfig::default()
        },
        "arceos-test-suit",
        "riscv32imac-unknown-none-elf",
        &metadata,
        root.path(),
    )
    .unwrap();
    let encoded = std_cargo
        .env
        .get("CARGO_ENCODED_RUSTFLAGS")
        .expect("environment rustflags must remain the active source");
    let flags = encoded.split('\x1f').collect::<Vec<_>>();
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "ax_riscv_privilege=\"s\""]),
        "missing S-mode privilege cfg in active rustflags: {flags:?}"
    );
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "ax_atomic_mode=\"arceos_rv32_musl_s_single\""]),
        "missing ArceOS S-mode atomic cfg in active rustflags: {flags:?}"
    );
    assert!(!std_cargo.env.contains_key("RUSTFLAGS"));
    assert!(
        !std_cargo
            .features
            .iter()
            .any(|feature| feature.rsplit('/').next() == Some("smp"))
    );

    let bare_cargo = prepare_bare_atomic(
        CommonConfig {
            max_cpu_num: Some(1),
            riscv_privilege: Some(RiscvPrivilege::Supervisor),
            env,
            ..CommonConfig::default()
        },
        "someboot",
        "riscv32imac-unknown-none-elf",
        &metadata,
    )
    .unwrap();
    let encoded = bare_cargo
        .env
        .get("CARGO_ENCODED_RUSTFLAGS")
        .expect("environment rustflags must remain the active source");
    let flags = encoded.split('\x1f').collect::<Vec<_>>();
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "ax_riscv_privilege=\"s\""]),
        "missing S-mode privilege cfg in active rustflags: {flags:?}"
    );
    assert!(
        flags
            .windows(2)
            .any(|pair| pair == ["--cfg", "ax_atomic_mode=\"bare_s_single\""]),
        "missing bare S-mode atomic cfg in active rustflags: {flags:?}"
    );
    assert!(!bare_cargo.env.contains_key("RUSTFLAGS"));
    assert_eq!(
        bare_cargo.env.get("AX_TARGET"),
        Some(&"riscv32imac-unknown-none-elf".to_string())
    );
}

#[test]
fn qemu_smp_must_match_single_hart_atomic_mode() {
    let metadata = repo_metadata();
    let base = CommonConfig {
        max_cpu_num: Some(1),
        riscv_privilege: Some(RiscvPrivilege::Supervisor),
        ..CommonConfig::default()
    };
    validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &base,
        &metadata,
        &qemu_image(),
        None,
        None,
    )
    .unwrap();
    validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &base,
        &metadata,
        &qemu_image(),
        None,
        Some(1),
    )
    .unwrap();
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &base,
        &metadata,
        &qemu_image(),
        None,
        Some(2),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("-smp 2"), "{error}");
    // CLI --smp overrides the configured QEMU -smp before launch.
    validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &base,
        &metadata,
        &qemu_image(),
        Some(1),
        Some(2),
    )
    .unwrap();
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &base,
        &metadata,
        &qemu_image(),
        Some(2),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("--smp 2"), "{error}");
    let hard_limit = CommonConfig {
        max_cpu_num: Some(2),
        riscv_privilege: Some(RiscvPrivilege::Supervisor),
        ..CommonConfig::default()
    };
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &hard_limit,
        &metadata,
        &qemu_image(),
        None,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("max_cpu_num=2"), "{error}");
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &hard_limit,
        &metadata,
        &qemu_image(),
        Some(1),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("max_cpu_num=2"), "{error}");
    let missing = CommonConfig {
        riscv_privilege: Some(RiscvPrivilege::Supervisor),
        ..CommonConfig::default()
    };
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &missing,
        &metadata,
        &qemu_image(),
        None,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("--smp 1"), "{error}");
    let machine = CommonConfig {
        max_cpu_num: Some(1),
        riscv_privilege: Some(RiscvPrivilege::Machine),
        ..CommonConfig::default()
    };
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &machine,
        &metadata,
        &qemu_image(),
        None,
        Some(1),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("#3613"), "{error}");
    let no_privilege = CommonConfig {
        max_cpu_num: Some(1),
        ..CommonConfig::default()
    };
    let error = validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &no_privilege,
        &metadata,
        &qemu_image(),
        None,
        Some(1),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("riscv_privilege"), "{error}");
    validate_qemu_atomic_smp(
        "riscv64gc-unknown-none-elf",
        &CommonConfig {
            max_cpu_num: Some(4),
            ..CommonConfig::default()
        },
        &metadata,
        &qemu_image(),
        Some(4),
        Some(4),
    )
    .unwrap();
}

#[test]
fn final_image_validation_rejects_smp_from_selected_package_features() {
    let metadata = repo_metadata();
    let config = CommonConfig {
        max_cpu_num: Some(1),
        riscv_privilege: Some(RiscvPrivilege::Supervisor),
        ..CommonConfig::default()
    };
    let mut wrapper = Cargo {
        package: "axplat-dyn-arceos".into(),
        features: vec!["app-arceos-helloworld".into()],
        args: vec!["--no-default-features".into()],
        ..Cargo::default()
    };
    validate_final_cargo_atomic_smp("riscv32imac-unknown-none-elf", &config, &metadata, &wrapper)
        .unwrap();

    // The selected platform graph itself must not reach ax-task/smp.
    wrapper.features.push("smp".into());
    let error = validate_final_cargo_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &config,
        &metadata,
        &wrapper,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("SMP"), "{error}");

    // Default features count when the Cargo invocation does not disable them.
    let default_wrapper = Cargo {
        package: "axplat-dyn-arceos".into(),
        features: vec!["app-arceos-helloworld".into()],
        ..Cargo::default()
    };
    let error = validate_final_cargo_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &config,
        &metadata,
        &default_wrapper,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("SMP"), "{error}");

    let mut suite = qemu_image();
    suite.features.push("atomic64".into());
    validate_final_cargo_atomic_smp("riscv32imac-unknown-none-elf", &config, &metadata, &suite)
        .unwrap();

    // A suite case feature (or its dependency graph) enabling SMP is rejected.
    suite.features.push("axplat-dyn/smp".into());
    let error =
        validate_final_cargo_atomic_smp("riscv32imac-unknown-none-elf", &config, &metadata, &suite)
            .unwrap_err()
            .to_string();
    assert!(error.contains("SMP"), "{error}");

    // 64-bit targets keep their existing SMP-capable configuration.
    let mut riscv64 = qemu_image();
    riscv64.features.push("smp".into());
    validate_final_cargo_atomic_smp("riscv64gc-unknown-none-elf", &config, &metadata, &riscv64)
        .unwrap();
}

#[test]
fn qemu_runtime_rejects_final_image_smp_features() {
    let metadata = repo_metadata();
    let config = CommonConfig {
        max_cpu_num: Some(1),
        riscv_privilege: Some(RiscvPrivilege::Supervisor),
        ..CommonConfig::default()
    };
    let mut cargo = qemu_image();
    cargo.features.push("smp".into());
    let error = super::validate_qemu_atomic_smp(
        "riscv32imac-unknown-none-elf",
        &config,
        &metadata,
        &cargo,
        Some(1),
        Some(1),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("SMP"), "{error}");
}

#[test]
fn explicit_smp_feature_forwarding_reaches_scheduler() {
    let metadata = repo_metadata();
    assert!(
        package_enables_feature(
            "axplat-dyn-arceos",
            &metadata,
            &["app-arceos-helloworld".into(), "smp".into()],
            false,
            "ax-task",
            "smp",
        )
        .unwrap()
    );
    assert!(
        !package_enables_feature(
            "axplat-dyn-arceos",
            &metadata,
            &["app-arceos-helloworld".into()],
            false,
            "ax-task",
            "smp",
        )
        .unwrap()
    );
    assert!(
        !package_enables_feature(
            "arceos-helloworld",
            &metadata,
            &["arceos".into()],
            false,
            "ax-task",
            "smp",
        )
        .unwrap()
    );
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

    for package in [
        "arceos-helloworld",
        "axplat-dyn-starry",
        "axplat-dyn-axvisor",
    ] {
        assert!(
            package_enables_mmu(package, &metadata, &[]).unwrap(),
            "{package} must resolve a paging-enabled dependency"
        );
    }
    assert!(package_enables_mmu("ax-runtime", &metadata, &["paging".into()]).unwrap());
    assert!(package_enables_mmu("ax-libc", &metadata, &["paging".into()]).unwrap());
    assert!(package_enables_mmu("ax-std", &metadata, &["dns".into()]).unwrap());
    assert!(package_enables_mmu("ax-runtime", &metadata, &["vmap-task-stack".into()]).unwrap());
    assert!(!package_enables_mmu("arceos", &metadata, &[]).unwrap());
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
