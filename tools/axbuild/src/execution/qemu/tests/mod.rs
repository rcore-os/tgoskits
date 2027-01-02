mod discovery;
mod rendering;

use ostool::run::qemu::QemuConfig;

use super::{BuildConfigRef, prepare_case_build_groups, resolve_smp_qemu_arg};

#[test]
fn resolve_smp_qemu_arg_handles_overrides_topologies_fallbacks_and_errors() {
    fn qemu_with_args(args: &[&str]) -> QemuConfig {
        QemuConfig {
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            ..QemuConfig::default()
        }
    }

    // Explicit CLI override replaces even a full topology argument.
    let mut cli_override = qemu_with_args(&["-m", "256M", "-smp", "cpus=4,sockets=2,cores=2"]);
    assert_eq!(
        resolve_smp_qemu_arg(&mut cli_override, Some(3), Some(4)).unwrap(),
        3
    );
    assert_eq!(cli_override.args, vec!["-m", "256M", "-smp", "3"]);

    // Plain numeric `-smp 5` overrides build `max_cpu_num = 4`.
    let mut plain_toml = qemu_with_args(&["-smp", "5"]);
    assert_eq!(
        resolve_smp_qemu_arg(&mut plain_toml, None, Some(4)).unwrap(),
        5
    );
    assert_eq!(plain_toml.args, vec!["-smp", "5"]);

    // Full QEMU topology argument is preserved verbatim while reporting guest_cpus.
    let topology = "cpus=4,sockets=2,cores=2,threads=1";
    let mut topology_toml = qemu_with_args(&["-m", "256M", "-smp", topology]);
    assert_eq!(
        resolve_smp_qemu_arg(&mut topology_toml, None, Some(8)).unwrap(),
        4
    );
    assert_eq!(topology_toml.args, vec!["-m", "256M", "-smp", topology]);

    // Missing `-smp` falls back to `max_cpu_num`, then default 1.
    let mut fallback_max = qemu_with_args(&["-m", "256M"]);
    assert_eq!(
        resolve_smp_qemu_arg(&mut fallback_max, None, Some(4)).unwrap(),
        4
    );
    assert_eq!(fallback_max.args, vec!["-m", "256M", "-smp", "4"]);

    let mut fallback_default = qemu_with_args(&["-m", "256M"]);
    assert_eq!(
        resolve_smp_qemu_arg(&mut fallback_default, None, None).unwrap(),
        1
    );
    assert_eq!(fallback_default.args, vec!["-m", "256M", "-smp", "1"]);

    // Unparseable or zero TOML `-smp` values fail explicitly without overwriting args.
    for invalid_args in [
        vec!["-smp", "sockets=2,cores=2"],
        vec!["-smp", "invalid"],
        vec!["-smp", "0"],
    ] {
        let mut invalid = qemu_with_args(&invalid_args);
        let original = invalid.args.clone();
        assert!(
            resolve_smp_qemu_arg(&mut invalid, None, Some(4)).is_err(),
            "expected invalid `-smp` {invalid_args:?} to fail"
        );
        assert_eq!(invalid.args, original);
    }

    // Structurally malformed `-smp` options (duplicate, trailing missing value, or
    // missing value before another option) fail before mutation even when CLI
    // `--smp` is specified.
    for malformed_args in [
        vec!["-smp", "2", "-smp", "5"],
        vec!["-smp"],
        vec!["-smp", "-m", "256M"],
    ] {
        for explicit_smp in [None, Some(3)] {
            let mut malformed = qemu_with_args(&malformed_args);
            let original = malformed.args.clone();
            assert!(
                resolve_smp_qemu_arg(&mut malformed, explicit_smp, Some(4)).is_err(),
                "expected malformed `-smp` {malformed_args:?} with explicit_smp={explicit_smp:?} \
                 to fail"
            );
            assert_eq!(malformed.args, original);
        }
    }
}

#[test]
fn prepare_build_groups_reuses_equal_cargo_identity_across_runtime_configs() {
    use std::path::PathBuf;

    use ostool::build::config::Cargo;

    #[derive(Debug)]
    struct Case {
        build_group: String,
        build_config_path: PathBuf,
    }

    impl BuildConfigRef for Case {
        fn build_group(&self) -> &str {
            &self.build_group
        }

        fn build_config_path(&self) -> &std::path::Path {
            &self.build_config_path
        }
    }

    let cases = vec![
        Case {
            build_group: "direct-acpi".into(),
            build_config_path: "/tmp/direct/build.toml".into(),
        },
        Case {
            build_group: "ovmf-acpi".into(),
            build_config_path: "/tmp/ovmf/build.toml".into(),
        },
    ];
    let cargo = Cargo {
        package: crate::axvisor::build::AXVISOR_PACKAGE.into(),
        bin: Some(crate::axvisor::build::AXVISOR_BIN.into()),
        target: "x86_64-unknown-none".into(),
        ..Cargo::default()
    };

    let groups = prepare_case_build_groups(&cases, |_| Ok(((), cargo.clone())))
        .expect("equal Cargo identities share one build group");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group.cases.len(), 2);
    assert_eq!(
        groups[0].group.cases[1].build_config_path,
        PathBuf::from("/tmp/ovmf/build.toml")
    );
}
