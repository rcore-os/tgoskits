use super::common::{expand, metadata_with_resolve, pkg, pkg_with_metadata};
use crate::checks::clippy::{
    AXSTD_STD_CLIPPY_FEATURES, AXSTD_STD_DEFAULT_FEATURE, AXSTD_STD_PACKAGE,
    check::{ClippyCheck, ClippyCheckKind},
    configurations::package_clippy_configurations,
    selection::incremental_clippy_selections,
    targets::docs_rs_targets,
};

#[test]
fn feature_expansion_ignores_default() {
    let packages = vec![pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[("default", &["feat-a"]), ("feat-b", &[]), ("feat-a", &[])],
        None,
    )];

    let checks = expand(&packages);

    assert_eq!(
        checks,
        vec![
            ClippyCheck {
                package: "alpha".into(),
                kind: ClippyCheckKind::Base,
                target: None,
                env: Vec::new(),
            },
            ClippyCheck {
                package: "alpha".into(),
                kind: ClippyCheckKind::Feature("feat-a".into()),
                target: None,
                env: Vec::new(),
            },
            ClippyCheck {
                package: "alpha".into(),
                kind: ClippyCheckKind::Feature("feat-b".into()),
                target: None,
                env: Vec::new(),
            },
        ]
    );
}

#[test]
fn feature_expansion_is_deterministic() {
    let packages = vec![
        pkg(
            "beta",
            "beta 0.1.0 (path+file:///tmp/beta)",
            &[("zeta", &[]), ("alpha", &[])],
            None,
        ),
        pkg(
            "alpha",
            "alpha 0.1.0 (path+file:///tmp/alpha)",
            &[("middle", &[]), ("default", &[])],
            None,
        ),
    ];

    let checks = expand(&packages);

    assert_eq!(
        checks
            .into_iter()
            .map(|check| check.label())
            .collect::<Vec<_>>(),
        vec![
            "beta (base)",
            "beta (feature: alpha)",
            "beta (feature: zeta)",
            "alpha (base)",
            "alpha (feature: middle)",
        ]
    );
}

#[test]
fn host_test_feature_lints_test_targets() {
    let checks = expand(&[pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[("host-test", &[])],
        None,
    )]);
    let host_test = checks
        .iter()
        .find(|check| check.label() == "alpha (feature: host-test)")
        .expect("host-test feature check should be planned");

    assert_eq!(
        host_test.cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            "alpha",
            "--tests",
            "--no-default-features",
            "--features",
            "host-test",
            "--",
            "-D",
            "warnings",
        ]
    );
}

#[test]
fn host_features_run_once_outside_the_docs_target_matrix() {
    let checks = expand(&[pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[
            ("host-test", &[]),
            ("host-integration", &["host-test"]),
            ("platform", &[]),
        ],
        Some(&["aarch64-unknown-none-softfloat", "x86_64-unknown-none"]),
    )]);
    for feature in ["host-test", "host-integration"] {
        let mut host = checks.iter().filter(
            |check| matches!(&check.kind, ClippyCheckKind::Feature(name) if name == feature),
        );
        let check = host.next().expect("host feature should be checked");
        assert!(host.next().is_none());
        assert_eq!(check.label(), format!("alpha (feature: {feature})"));
        let args = check.cargo_args();
        assert!(!args.iter().any(|arg| arg == "--target"));
        assert_eq!(
            args.iter().any(|arg| arg == "--tests"),
            feature == "host-test"
        );
    }
}

#[test]
fn clippy_preserves_target_and_dependency_compilation_boundaries() {
    let target = "x86_64-unknown-linux-gnu";
    let check = ClippyCheck {
        package: "host-package".into(),
        kind: ClippyCheckKind::Base,
        target: Some(target.into()),
        env: Vec::new(),
    };

    let invocation = check.cargo_invocation();

    assert!(
        invocation
            .args
            .windows(2)
            .any(|args| args == ["--target", target])
    );
    assert!(!invocation.args.iter().any(|arg| arg == "json-target-spec"));
    assert!(invocation.env.is_empty());

    for (target, required) in [
        ("x86_64-unknown-none", "chacha20_backend=\"soft\""),
        (
            "aarch64-unknown-none-softfloat",
            "-Cllvm-args=--max-store-memcpy=16",
        ),
    ] {
        let check = ClippyCheck {
            package: "kernel".into(),
            kind: ClippyCheckKind::Configuration {
                name: "source-only".into(),
                features: Vec::new(),
                rustflags: vec!["--cfg".into(), "clippy_source_only".into()],
            },
            target: Some(target.into()),
            env: Vec::new(),
        };
        let invocation = check.cargo_invocation();
        let boundary = invocation.args.iter().position(|arg| arg == "--").unwrap();
        let flags = invocation
            .env
            .iter()
            .find(|(key, _)| key == "CARGO_ENCODED_RUSTFLAGS")
            .map(|(_, value)| value.split('\x1f').map(str::to_owned).collect::<Vec<_>>())
            .or_else(|| {
                invocation.args[..boundary]
                    .windows(2)
                    .filter(|args| args[0] == "--config")
                    .find_map(|args| {
                        let config: toml::Table = args[1].parse().unwrap();
                        Some(
                            config
                                .get("target")?
                                .get(target)?
                                .get("rustflags")?
                                .as_array()?
                                .iter()
                                .map(|flag| flag.as_str().unwrap().to_owned())
                                .collect(),
                        )
                    })
            })
            .expect("target policy must configure Cargo dependencies before the -- boundary");
        assert!(flags.iter().any(|flag| flag == required));
        assert_eq!(
            &invocation.args[boundary + 1..],
            ["--cfg", "clippy_source_only", "-D", "warnings"],
            "per-check source cfg must stay local to the selected crate"
        );
    }
}

#[test]
fn incremental_selection_checks_changed_packages_and_affected_os_roots_only() {
    let selected = incremental_clippy_selections(
        vec!["shared".into(), "ax-std".into()],
        vec![
            "app".into(),
            "ax-std".into(),
            "intermediate".into(),
            "shared".into(),
            "starry".into(),
        ],
    );

    assert_eq!(
        selected,
        (
            vec!["ax-std".into(), "shared".into()],
            vec!["starry".into()]
        )
    );
}

#[test]
fn incremental_selection_keeps_changed_unsupported_package_for_filtering() {
    let selected = incremental_clippy_selections(
        vec!["axvisor".into()],
        vec!["axvisor".into(), "axvm".into()],
    );

    assert_eq!(selected, (vec!["axvisor".into()], vec![]));
}

#[test]
fn incremental_os_roots_check_defaults_per_target_unless_changed() {
    let packages = vec![
        pkg(
            "alpha",
            "alpha 0.1.0 (path+file:///tmp/alpha)",
            &[("feat-a", &[])],
            None,
        ),
        pkg_with_metadata(
            "starry",
            "starry 0.1.0 (path+file:///tmp/starry)",
            &[("feat-b", &[])],
            serde_json::json!({
                "docs.rs": {"targets": ["aarch64-unknown-none-softfloat", "x86_64-unknown-none"]},
                "clippy": {
                    "configurations": [{
                        "name": "aarch64-system",
                        "target": "aarch64-unknown-none-softfloat",
                    }],
                },
            }),
        ),
    ];
    let metadata =
        metadata_with_resolve(packages.clone(), &[("alpha", &[]), ("starry", &["alpha"])]);
    let checks = crate::checks::clippy::expand::expand_clippy_checks(
        &packages[..1],
        &packages[1..],
        &metadata,
    )
    .unwrap();
    assert_eq!(checks.len(), 4);
    assert_eq!(
        checks[0].cargo_args(),
        ["clippy", "--no-deps", "-p", "alpha", "--", "-D", "warnings"]
    );
    assert!(checks[1].cargo_args().contains(&"feat-a".into()));
    for (check, target) in checks[2..]
        .iter()
        .zip(["aarch64-unknown-none-softfloat", "x86_64-unknown-none"])
    {
        assert_eq!(
            check.cargo_args(),
            ["check", "-p", "starry", "--target", target]
        );
        let invocation = check.cargo_invocation();
        assert_eq!(
            invocation.args[4],
            format!("tools/targets/bare/{target}.json")
        );
        assert!(invocation.args.contains(&"build-std=core,alloc".into()));
        assert!(!invocation.args.iter().any(|arg| arg == "--"));
    }

    let direct = expand(&packages[1..]);
    assert_eq!(direct.len(), 5);
    assert!(
        direct
            .iter()
            .all(|check| check.cargo_args().contains(&"--no-deps".into()))
    );
}

#[test]
fn axstd_default_feature_no_deps_check_keeps_no_deps_flag() {
    let check = ClippyCheck {
        package: AXSTD_STD_PACKAGE.into(),
        kind: ClippyCheckKind::Feature(AXSTD_STD_DEFAULT_FEATURE.into()),
        target: None,
        env: Vec::new(),
    };

    assert_eq!(
        check.cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            AXSTD_STD_PACKAGE,
            "--no-default-features",
            "--features",
            AXSTD_STD_CLIPPY_FEATURES,
            "--",
            "-D",
            "warnings",
        ]
    );
}

#[test]
fn package_without_features_yields_only_base_check() {
    let checks = expand(&[pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[],
        None,
    )]);

    assert_eq!(
        checks,
        vec![ClippyCheck {
            package: "alpha".into(),
            kind: ClippyCheckKind::Base,
            target: None,
            env: Vec::new(),
        }]
    );
}

#[test]
fn package_with_features_yields_base_plus_each_feature() {
    let checks = expand(&[pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[("b", &[]), ("a", &[])],
        None,
    )]);

    assert_eq!(
        checks[0].cargo_args(),
        vec!["clippy", "--no-deps", "-p", "alpha", "--", "-D", "warnings"]
    );
    assert_eq!(
        checks[1].cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            "alpha",
            "--no-default-features",
            "--features",
            "a",
            "--",
            "-D",
            "warnings",
        ]
    );
    assert_eq!(
        checks[2].cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            "alpha",
            "--no-default-features",
            "--features",
            "b",
            "--",
            "-D",
            "warnings",
        ]
    );
}

#[test]
fn docs_rs_targets_expand_base_and_feature_checks() {
    let checks = expand(&[pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[("b", &[]), ("a", &[])],
        Some(&["riscv64gc-unknown-none-elf"]),
    )]);

    assert_eq!(
        checks[0].cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            "alpha",
            "--target",
            "riscv64gc-unknown-none-elf",
            "--",
            "-D",
            "warnings",
        ]
    );
    assert_eq!(
        checks[1].cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            "alpha",
            "--no-default-features",
            "--features",
            "a",
            "--target",
            "riscv64gc-unknown-none-elf",
            "--",
            "-D",
            "warnings",
        ]
    );
    assert_eq!(
        checks[2].label(),
        "alpha (feature: b, target: riscv64gc-unknown-none-elf)"
    );
}

#[test]
fn docs_rs_targets_are_normalized_to_workspace_toolchain_targets() {
    let checks = expand(&[pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[],
        Some(&["loongarch64-unknown-none"]),
    )]);

    assert_eq!(
        checks[0].label(),
        "alpha (base, target: loongarch64-unknown-none-softfloat)"
    );
}

#[test]
fn empty_docs_rs_targets_fall_back_to_host_clippy() {
    let package = pkg(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[],
        Some(&[]),
    );

    assert!(docs_rs_targets(&package).is_empty());
    assert_eq!(
        expand(&[package])[0].cargo_args(),
        vec!["clippy", "--no-deps", "-p", "alpha", "--", "-D", "warnings"]
    );
}

#[test]
fn package_clippy_configurations_expand_target_feature_sets() {
    let checks = expand(&[pkg_with_metadata(
        "arm-perf-fixture",
        "arm-perf-fixture 0.1.0 (path+file:///tmp/arm-perf-fixture)",
        &[("default", &["dynamic-debug"]), ("dynamic-debug", &[])],
        serde_json::json!({
            "clippy": {
                "configurations": [{
                    "name": "aarch64-system",
                    "target": "aarch64-unknown-none-softfloat",
                    "features": [
                        "ax-runtime/display",
                        "input",
                        "smp",
                    ],
                    "env": {
                        "AX_ARCH": "aarch64",
                        "AX_LOG": "warn",
                        "AX_TARGET": "aarch64-unknown-none-softfloat",
                        "SMP": "4",
                    },
                }],
            },
        }),
    )]);

    let target_configuration = checks
        .iter()
        .find(|check| {
            check.label()
                == "arm-perf-fixture (configuration: aarch64-system, features: \
                    ax-runtime/display,input,smp, target: aarch64-unknown-none-softfloat)"
        })
        .expect("aarch64 system configuration should be planned");

    assert_eq!(
        target_configuration.cargo_args(),
        vec![
            "clippy",
            "--no-deps",
            "-p",
            "arm-perf-fixture",
            "--features",
            "ax-runtime/display,input,smp",
            "--target",
            "aarch64-unknown-none-softfloat",
            "--",
            "-D",
            "warnings",
        ]
    );
    assert_eq!(
        target_configuration.env,
        vec![
            ("AX_ARCH".into(), "aarch64".into()),
            ("AX_LOG".into(), "warn".into()),
            ("AX_TARGET".into(), "aarch64-unknown-none-softfloat".into()),
            ("SMP".into(), "4".into()),
        ]
    );
}

#[test]
fn package_clippy_configuration_lints_source_with_rustflags() {
    let checks = expand(&[pkg_with_metadata(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[("axtest", &[]), ("smp", &[])],
        serde_json::json!({
            "clippy": {
                "configurations": [{
                    "name": "loongarch64-axtest-source",
                    "target": "loongarch64-unknown-none-softfloat",
                    "features": ["axtest", "smp"],
                    "rustflags": ["--cfg", "axtest", "--check-cfg", "cfg(axtest)"],
                }],
            },
        }),
    )]);
    let check = checks
        .iter()
        .find(|check| {
            check
                .label()
                .contains("configuration: loongarch64-axtest-source")
        })
        .expect("source configuration should be planned");

    assert_eq!(
        check.cargo_args(),
        [
            "clippy",
            "--no-deps",
            "-p",
            "alpha",
            "--features",
            "axtest,smp",
            "--target",
            "loongarch64-unknown-none-softfloat",
            "--",
            "--cfg",
            "axtest",
            "--check-cfg",
            "cfg(axtest)",
            "-D",
            "warnings",
        ]
    );
}

#[test]
fn duplicate_package_clippy_configuration_names_are_rejected() {
    let package = pkg_with_metadata(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[],
        serde_json::json!({
            "clippy": {
                "configurations": [
                    {
                        "name": "aarch64-system",
                        "target": "aarch64-unknown-none-softfloat",
                    },
                    {
                        "name": "aarch64-system",
                        "target": "aarch64-unknown-none-softfloat",
                    },
                ],
            },
        }),
    );

    let err = package_clippy_configurations(&package).unwrap_err();

    assert_eq!(
        err.to_string(),
        "duplicate clippy configuration `aarch64-system` for `alpha`"
    );
}

#[test]
fn package_clippy_configuration_rejects_empty_rustflags() {
    let package = pkg_with_metadata(
        "alpha",
        "alpha 0.1.0 (path+file:///tmp/alpha)",
        &[],
        serde_json::json!({
            "clippy": {
                "configurations": [{
                    "name": "aarch64-source",
                    "target": "aarch64-unknown-none-softfloat",
                    "rustflags": ["--cfg", ""],
                }],
            },
        }),
    );

    let err = package_clippy_configurations(&package).unwrap_err();

    assert_eq!(
        err.to_string(),
        "clippy configuration `aarch64-source` rustflag for `alpha` must be non-empty and trimmed"
    );
}

#[cfg(test)]
mod batch_suite_tests {
    use crate::checks::clippy::{
        configurations::package_clippy_configurations, tests::common::pkg_with_metadata,
    };

    #[test]
    fn batch_entry_checks_follow_catalog_features_and_real_build_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir(root.join("entry")).unwrap();
        let declaration = r#"
schema_version = 1
run_order = ["cold", "warm"]
[execution]
batch_env="DEMO_BATCH"
members_env="DEMO_MEMBER"
completion="DEMO_OK batch={batch} selection={selection}"
[batches.cold]
package = "entry-demo"
arch = "riscv64"
image = "std"
mode = "normal"
build_config = "cold.toml"
qemu_config = "run.toml"
[[batches.cold.tests]]
id = "transport"
name = "transport transfer"
entry = "example::transport::run"
features = ["transport/receive"]
[batches.warm]
package = "entry-demo"
arch = "riscv64"
image = "std"
mode = "normal"
build_config = "warm.toml"
qemu_config = "run.toml"
features = ["transport/fast-path"]
[[batches.warm.tests]]
id = "transport"
name = "transport transfer"
entry = "example::transport::run"
features = ["transport/receive"]
"#;
        std::fs::write(root.join("matrix.toml"), declaration).unwrap();
        std::fs::write(root.join("cold.toml"), "max_cpu_num = 2").unwrap();
        std::fs::write(root.join("warm.toml"), "max_cpu_num = 4").unwrap();
        let mut package = pkg_with_metadata(
            "entry-demo",
            "entry-demo 0.1.0 (path+file:///tmp/entry-demo)",
            &[],
            serde_json::json!({
                "docs.rs": {"targets": ["riscv64gc-unknown-linux-musl"]},
                "clippy": {"batch_suite": {"path": "../matrix.toml"}},
            }),
        );
        package.manifest_path = root.join("entry/Cargo.toml").to_str().unwrap().into();
        let checks = package_clippy_configurations(&package).unwrap();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].features, ["transport/receive"]);
        assert!(
            checks[1]
                .features
                .contains(&"transport/fast-path".to_owned())
        );
        assert!(
            checks[0]
                .env
                .contains(&("DEMO_BATCH".to_owned(), "cold".to_owned()))
        );
        assert!(checks[0].env.contains(&("SMP".to_owned(), "2".to_owned())));
        assert!(checks[1].env.contains(&("SMP".to_owned(), "4".to_owned())));
        std::fs::write(root.join("warm.toml"), "max_cpu_num = 0").unwrap();
        assert!(package_clippy_configurations(&package).is_err());
    }
}
