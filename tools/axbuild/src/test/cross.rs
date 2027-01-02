use std::{collections::BTreeSet, ffi::OsString, path::Path, process::Command};

use anyhow::{Context, bail, ensure};
use cargo_metadata::{Metadata, Package};
use clap::Args;
use serde::Deserialize;

use super::suite::{
    Case, Entry, Target,
    companion::{validate_features, validate_label},
};
use crate::{
    context::cross_compile_spec_for_arch_checked,
    support::{process::find_host_binary_candidates, rustup},
};

const STATIC_RUSTFLAGS: &str = "-C target-feature=+crt-static";

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub(crate) struct CrossTestArgs {
    /// Target architecture used to select the Rust musl target and qemu-user runner
    #[arg(long)]
    pub(crate) arch: String,

    /// Workspace package to test; may be repeated
    #[arg(short = 'p', long = "package", required = true)]
    pub(crate) packages: Vec<String>,

    /// Cargo features, separated by commas
    #[arg(long, value_delimiter = ',')]
    pub(crate) features: Vec<String>,

    /// Disable package default features
    #[arg(long)]
    pub(crate) no_default_features: bool,

    /// Test only the package library
    #[arg(long)]
    pub(crate) lib: bool,

    /// Optional cargo test name filter
    pub(crate) name_filter: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CrossTestPlan {
    cargo_args: Vec<String>,
    envs: Vec<(String, OsString)>,
}

impl CrossTestPlan {
    fn new(args: &CrossTestArgs, rust_target: &str, linker: &Path, qemu_runner: &Path) -> Self {
        let mut cargo_args = vec!["test".to_string()];
        for package in &args.packages {
            cargo_args.extend(["--package".to_string(), package.clone()]);
        }
        cargo_args.extend(["--target".to_string(), rust_target.to_string()]);
        if !args.features.is_empty() {
            cargo_args.extend(["--features".to_string(), args.features.join(",")]);
        }
        if args.no_default_features {
            cargo_args.push("--no-default-features".to_string());
        }
        if args.lib {
            cargo_args.push("--lib".to_string());
        }
        if let Some(name_filter) = &args.name_filter {
            cargo_args.push(name_filter.clone());
        }

        let target_env = rust_target.to_uppercase().replace('-', "_");
        let envs = vec![
            (
                format!("CARGO_TARGET_{target_env}_LINKER"),
                linker.as_os_str().to_os_string(),
            ),
            (
                format!("CARGO_TARGET_{target_env}_RUNNER"),
                qemu_runner.as_os_str().to_os_string(),
            ),
            ("RUSTFLAGS".to_string(), OsString::from(STATIC_RUSTFLAGS)),
        ];

        Self { cargo_args, envs }
    }
}

pub(crate) fn run(args: CrossTestArgs) -> anyhow::Result<()> {
    run_in(&std::env::current_dir()?, args)
}

pub(crate) fn run_in(root: &Path, args: CrossTestArgs) -> anyhow::Result<()> {
    let spec = cross_compile_spec_for_arch_checked(&args.arch)?;
    let qemu_runner = find_host_binary_candidates(spec.qemu_user_binaries)?;
    let linker = find_host_binary_candidates(&["rust-lld"])?;

    rustup::ensure_target(spec.rust_musl_target)?;
    let plan = CrossTestPlan::new(&args, spec.rust_musl_target, &linker, &qemu_runner);

    let mut command = Command::new("cargo");
    command.current_dir(root).args(&plan.cargo_args).envs(
        plan.envs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_os_str())),
    );
    let output = command.output().with_context(|| {
        format!(
            "failed to run workspace crate tests for `{}` through {}",
            args.arch,
            qemu_runner.display()
        )
    })?;
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    verify_cross_test_output(&args.arch, output.status.success(), &output.stdout)
}

fn verify_cross_test_output(arch: &str, success: bool, stdout: &[u8]) -> anyhow::Result<()> {
    if !success {
        bail!("workspace crate cross-test failed for `{arch}`");
    }
    let tests_run = super::std::count_test_cases(stdout);
    if tests_run == 0 {
        bail!("cross-test matched no tests for `{arch}`");
    }
    Ok(())
}

/// One package-owned cross-test invocation on an OS/architecture pair.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CrossRegistration {
    os: String,
    arches: Vec<String>,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    no_default_features: bool,
    #[serde(default)]
    lib: bool,
    name_filter: Option<String>,
}

pub(super) fn discover(
    metadata: &Metadata,
    include: impl Fn(&Target) -> bool,
) -> anyhow::Result<Vec<(Target, Entry<CrossTestArgs>)>> {
    let mut entries = Vec::new();
    for package in metadata.workspace_packages() {
        let Some(value) = package.metadata.get("cross-test") else {
            continue;
        };
        discover_package(metadata, package, value, &include, &mut entries)
            .with_context(|| format!("invalid cross-test suite in {}", package.manifest_path))?;
    }
    Ok(entries)
}

fn discover_package(
    metadata: &Metadata,
    package: &Package,
    value: &serde_json::Value,
    include: &impl Fn(&Target) -> bool,
    entries: &mut Vec<(Target, Entry<CrossTestArgs>)>,
) -> anyhow::Result<()> {
    let registrations: Vec<CrossRegistration> = serde_json::from_value(value.clone())?;
    ensure!(
        !registrations.is_empty(),
        "cross-test suite must declare at least one invocation"
    );
    let mut unique = BTreeSet::new();
    for registration in registrations {
        let leaf = registration.validate(metadata, package)?;
        let id = format!("cross-test/{}/{leaf}", package.name);
        for arch in &registration.arches {
            ensure!(
                unique.insert((registration.os.clone(), arch.clone(), id.clone())),
                "duplicate `{id}` for {}/{}",
                registration.os,
                arch
            );
            let target = Target {
                os: registration.os.clone(),
                env: "qemu".into(),
                name: arch.clone(),
            };
            if include(&target) {
                entries.push((
                    target,
                    Entry {
                        case: Case {
                            batch: id.clone(),
                            id: id.clone(),
                            variant: "default".into(),
                            build: Some(package.manifest_path.as_std_path().to_path_buf()),
                            ..Case::default()
                        },
                        payload: CrossTestArgs {
                            arch: arch.clone(),
                            packages: vec![package.name.to_string()],
                            features: registration.features.clone(),
                            no_default_features: registration.no_default_features,
                            lib: registration.lib,
                            name_filter: registration.name_filter.clone(),
                        },
                    },
                ));
            }
        }
    }
    Ok(())
}

impl CrossRegistration {
    fn validate(&self, metadata: &Metadata, package: &Package) -> anyhow::Result<&str> {
        ensure!(
            matches!(self.os.as_str(), "arceos" | "starry" | "axvisor"),
            "unsupported suite OS `{}`",
            self.os
        );
        ensure!(
            !self.arches.is_empty(),
            "cross-test must declare at least one architecture"
        );
        for arch in &self.arches {
            cross_compile_spec_for_arch_checked(arch)?;
        }
        if self.lib {
            ensure!(
                package.targets.iter().any(|target| target.is_lib()),
                "--lib matches no library target"
            );
        } else {
            ensure!(
                package.targets.iter().any(|target| target.test),
                "cross-test package has no testable targets"
            );
        }
        let mut unique = BTreeSet::new();
        for feature in &self.features {
            ensure!(
                unique.insert(feature),
                "duplicate cross-test feature `{feature}`"
            );
        }
        validate_features(metadata, package, self.features.iter().map(String::as_str))?;
        let leaf = self
            .name_filter
            .as_deref()
            .unwrap_or(if self.lib { "lib" } else { "all" });
        validate_label(leaf)?;
        if self.name_filter.is_some() {
            ensure!(
                !matches!(leaf, "lib" | "all"),
                "reserved cross-test filter `{leaf}`"
            );
        }
        Ok(leaf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_test_rejects_zero_matched_tests() {
        let error = verify_cross_test_output("aarch64", true, b"running 0 tests\n").unwrap_err();
        assert!(error.to_string().contains("matched no tests"));
    }

    #[test]
    fn cross_test_accepts_passing_run_with_executed_tests() {
        verify_cross_test_output("aarch64", true, b"running 4 tests\n").unwrap();
    }
}
