use std::{collections::HashSet, path::Path};

use anyhow::{Context, bail};
use cargo_metadata::{Metadata, Package};
use clap::Args;
use serde::Deserialize;
use serde_json::Value;

use crate::support::{git::IncrementalPackageSelection, process::run_cargo_output};

#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StdTestArgs {
    /// Run std tests only for workspace packages affected since the git ref
    #[arg(long, value_name = "REF")]
    pub(crate) since: Option<String>,
    /// Fall back to all admitted std tests when `--since` is empty or unavailable
    #[arg(long)]
    pub(crate) fallback_full: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageFeatureProfile {
    name: String,
    #[serde(default)]
    no_default_features: bool,
    #[serde(default)]
    features: Vec<String>,
}

struct StdTestPackage {
    name: String,
    profiles: Vec<PackageFeatureProfile>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CargoTestInvocation {
    package: String,
    no_default_features: bool,
    features: Vec<String>,
}

#[derive(Clone, Debug)]
struct CargoRunOutput {
    success: bool,
    tests_run: usize,
}

pub(crate) fn run_std_test_command(args: &StdTestArgs) -> anyhow::Result<()> {
    let workspace_manifest = crate::context::workspace_manifest_path()?;
    let metadata = if args.since.is_some() {
        crate::context::workspace_metadata_root_manifest_with_deps(&workspace_manifest)
    } else {
        crate::context::workspace_metadata_root_manifest(&workspace_manifest)
    }
    .context("failed to load cargo metadata")?;
    run_std_tests_with_selection(&metadata, &mut ProcessCargoRunner, |packages| {
        select_std_test_packages(args, &metadata, packages)
    })
}

/// Validate all admitted std test packages without running tests.
pub(crate) fn check_std_catalog() -> anyhow::Result<()> {
    let manifest = crate::context::workspace_manifest_path()?;
    let metadata = crate::context::workspace_metadata_root_manifest(&manifest)
        .context("failed to load cargo metadata")?;
    load_std_catalog(&metadata)?;
    Ok(())
}

fn run_std_tests_with_selection<R: CargoRunner>(
    metadata: &Metadata,
    runner: &mut R,
    select: impl FnOnce(Vec<StdTestPackage>) -> Vec<StdTestPackage>,
) -> anyhow::Result<()> {
    let workspace_root = metadata.workspace_root.as_std_path();
    let packages = select(load_std_catalog(metadata)?);

    println!(
        "running std tests for {} package(s) from Cargo metadata",
        packages.len()
    );
    if packages.is_empty() {
        println!("no affected std test packages selected");
        return Ok(());
    }

    let failed = run_std_tests(runner, workspace_root, &packages)?;

    if failed.is_empty() {
        println!("all std tests passed");
        return Ok(());
    }

    eprintln!(
        "std tests failed for {} package(s): {}",
        failed.len(),
        failed.join(", ")
    );
    bail!("std test run failed")
}

fn load_std_catalog(metadata: &Metadata) -> anyhow::Result<Vec<StdTestPackage>> {
    let mut workspace = metadata.workspace_packages();
    // Cargo's package traversal order is not the host test execution order.
    workspace.sort_unstable_by(|left, right| left.name.cmp(&right.name));

    let mut packages = Vec::new();
    for package in workspace {
        if let Some(profiles) = declared_profiles(package)? {
            packages.push(StdTestPackage {
                name: package.name.to_string(),
                profiles,
            });
        }
    }
    Ok(packages)
}

fn declared_profiles(package: &Package) -> anyhow::Result<Option<Vec<PackageFeatureProfile>>> {
    let Some(axbuild) = package.metadata.get("axbuild") else {
        return Ok(None);
    };
    let Some(axbuild) = axbuild.as_object() else {
        bail!(
            "{}: package `{}` must use a table for [package.metadata.axbuild]",
            package.manifest_path,
            package.name
        );
    };
    if axbuild.get("std_test_features").is_some() {
        bail!(
            "{}: package `{}` uses obsolete [package.metadata.axbuild].std_test_features; use \
             std_test_profiles",
            package.manifest_path,
            package.name
        );
    }
    let Some(value) = axbuild.get("std_test_profiles") else {
        return Ok(None);
    };
    parse_std_profiles(value, |feature| package.features.contains_key(feature))
        .with_context(|| {
            format!(
                "{}: invalid [package.metadata.axbuild].std_test_profiles for package `{}`",
                package.manifest_path, package.name
            )
        })
        .map(Some)
}

fn parse_std_profiles(
    value: &Value,
    is_feature: impl Fn(&str) -> bool,
) -> anyhow::Result<Vec<PackageFeatureProfile>> {
    let entries = value
        .as_array()
        .filter(|entries| !entries.is_empty())
        .context("expected a nonempty array of profiles")?;
    let profiles: Vec<PackageFeatureProfile> = entries
        .iter()
        .enumerate()
        .map(|(index, value)| {
            serde_json::from_value(value.clone())
                .with_context(|| format!("invalid profile at entry {}", index + 1))
        })
        .collect::<anyhow::Result<_>>()?;

    let mut names = HashSet::new();
    let mut combinations = HashSet::new();
    for (index, profile) in profiles.iter().enumerate() {
        let name = profile.name.as_str();
        if name.is_empty() || name.trim() != name {
            bail!(
                "profile at entry {} must have a nonempty, trimmed name",
                index + 1
            );
        }
        if !names.insert(name) {
            bail!("duplicate profile name `{name}`");
        }
        let mut features = Vec::with_capacity(profile.features.len());
        for feature in &profile.features {
            if !is_feature(feature) {
                bail!("profile `{name}` selects unknown feature `{feature}`");
            }
            features.push(feature.as_str());
        }
        features.sort_unstable();
        if let Some(pair) = features.windows(2).find(|pair| pair[0] == pair[1]) {
            bail!("profile `{name}` selects duplicate feature `{}`", pair[0]);
        }
        if !combinations.insert((profile.no_default_features, features)) {
            bail!("profile `{name}` duplicates an earlier Cargo feature combination");
        }
    }
    Ok(profiles)
}

fn run_std_tests<R: CargoRunner>(
    runner: &mut R,
    workspace_root: &Path,
    packages: &[StdTestPackage],
) -> anyhow::Result<Vec<String>> {
    let mut failed = Vec::new();

    for (index, package) in packages.iter().enumerate() {
        println!(
            "[{}/{}] running {} std test profile(s) for {}",
            index + 1,
            packages.len(),
            package.profiles.len(),
            package.name
        );

        if run_feature_profiles(runner, workspace_root, &package.name, &package.profiles)? {
            println!("ok: {}", package.name);
        } else {
            eprintln!("failed: {}", package.name);
            failed.push(package.name.clone());
        }
    }

    Ok(failed)
}

fn run_feature_profiles<R: CargoRunner>(
    runner: &mut R,
    workspace_root: &Path,
    package: &str,
    profiles: &[PackageFeatureProfile],
) -> anyhow::Result<bool> {
    let mut passed = true;

    for profile in profiles {
        if !run_feature_profile(runner, workspace_root, package, profile)? {
            passed = false;
        }
    }

    Ok(passed)
}

fn run_feature_profile<R: CargoRunner>(
    runner: &mut R,
    workspace_root: &Path,
    package: &str,
    profile: &PackageFeatureProfile,
) -> anyhow::Result<bool> {
    let invocation = CargoTestInvocation::for_profile(package, profile);
    println!("cargo {}", invocation.args().join(" "));
    let executed = runner.run(workspace_root, &invocation)?;
    if !executed.success || executed.tests_run == 0 {
        eprintln!("profile `{}` tests failed", profile.name);
    }
    Ok(executed.success && executed.tests_run > 0)
}

impl CargoTestInvocation {
    fn for_profile(package: &str, profile: &PackageFeatureProfile) -> Self {
        Self {
            package: package.to_owned(),
            no_default_features: profile.no_default_features,
            features: profile.features.clone(),
        }
    }

    fn args(&self) -> Vec<String> {
        let mut args = vec!["test".into(), "-p".into(), self.package.clone()];
        if self.no_default_features {
            args.push("--no-default-features".into());
        }
        if !self.features.is_empty() {
            args.push("--features".into());
            args.push(self.features.join(","));
        }
        args
    }
}

fn select_std_test_packages(
    args: &StdTestArgs,
    metadata: &Metadata,
    all_packages: Vec<StdTestPackage>,
) -> Vec<StdTestPackage> {
    match args.since.as_deref() {
        None => all_packages,
        Some(since) => {
            let since = since.trim();
            let selection = if since.is_empty() && args.fallback_full {
                IncrementalPackageSelection::Full {
                    reason: "incremental base ref is empty".to_string(),
                }
            } else {
                let workspace_packages = workspace_packages(metadata);
                crate::support::git::select_incremental_packages(
                    metadata.workspace_root.as_std_path(),
                    metadata,
                    &workspace_packages,
                    since,
                )
                .unwrap_or_else(|error| IncrementalPackageSelection::Full {
                    reason: format!("incremental std test selection failed: {error:#}"),
                })
            };
            match &selection {
                IncrementalPackageSelection::Packages { changed, affected } => println!(
                    "incremental std tests since {since}: changed [{}], affected [{}]",
                    changed.join(", "),
                    affected.join(", ")
                ),
                IncrementalPackageSelection::Full { reason } => println!(
                    "incremental std test selection fell back to all admitted packages: {reason}"
                ),
            }
            select_std_packages(all_packages, &selection)
        }
    }
}

fn workspace_packages(metadata: &Metadata) -> Vec<Package> {
    metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
        .cloned()
        .collect()
}

fn select_std_packages(
    mut packages: Vec<StdTestPackage>,
    selection: &IncrementalPackageSelection,
) -> Vec<StdTestPackage> {
    let IncrementalPackageSelection::Packages { affected, .. } = selection else {
        return packages;
    };
    let affected = affected.iter().map(String::as_str).collect::<HashSet<_>>();
    packages.retain(|package| affected.contains(package.name.as_str()));
    packages
}

trait CargoRunner {
    fn run(
        &mut self,
        workspace_root: &Path,
        invocation: &CargoTestInvocation,
    ) -> anyhow::Result<CargoRunOutput>;
}

struct ProcessCargoRunner;

impl CargoRunner for ProcessCargoRunner {
    fn run(
        &mut self,
        workspace_root: &Path,
        invocation: &CargoTestInvocation,
    ) -> anyhow::Result<CargoRunOutput> {
        let args = invocation.args();
        let output = run_cargo_output(workspace_root, &args)?;
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        let tests_run = count_test_cases(&output.stdout);
        Ok(CargoRunOutput {
            success: output.status.success() && tests_run > 0,
            tests_run,
        })
    }
}

pub(crate) fn count_test_cases(output: &[u8]) -> usize {
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("running ")?;
            let (count, suffix) = rest.split_once(' ')?;
            if suffix == "test" || suffix == "tests" {
                count.parse::<usize>().ok()
            } else {
                None
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::PathBuf};

    use super::*;

    #[test]
    fn incremental_run_preserves_name_and_profile_order_for_admitted_packages() {
        let (_root, metadata) = workspace_with_std_metadata(&[
            (
                "zeta",
                r#"
[[package.metadata.axbuild.std_test_profiles]]
name = "render-only"
no_default_features = true
features = ["render"]

[[package.metadata.axbuild.std_test_profiles]]
name = "default"
"#,
            ),
            ("untested", ""),
            ("unaffected", DEFAULT_PROFILE),
            ("alpha", DEFAULT_PROFILE),
        ]);
        let mut runner = FakeCargoRunner::succeeding();
        let selection = IncrementalPackageSelection::Packages {
            changed: vec!["zeta".to_owned()],
            affected: ["zeta", "untested", "alpha"].map(str::to_owned).to_vec(),
        };

        run_std_tests_with_selection(&metadata, &mut runner, |packages| {
            select_std_packages(packages, &selection)
        })
        .unwrap();

        let commands: Vec<_> = runner
            .invocations
            .iter()
            .map(|(_, invocation)| invocation.args())
            .collect();
        assert_eq!(
            commands,
            [
                vec!["test", "-p", "alpha"],
                vec![
                    "test",
                    "-p",
                    "zeta",
                    "--no-default-features",
                    "--features",
                    "render"
                ],
                vec!["test", "-p", "zeta"],
            ]
        );
    }

    #[test]
    fn full_run_rejects_invalid_std_profile_before_execution() {
        let (_root, metadata) = workspace_with_std_metadata(&[(
            "alpha",
            r#"
[[package.metadata.axbuild.std_test_profiles]]
name = "invalid"
features = ["unknown-feature"]
"#,
        )]);
        let mut runner = FakeCargoRunner::succeeding();

        let error = run_std_tests_with_selection(&metadata, &mut runner, std::convert::identity)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("Cargo.toml"), "{message}");
        assert!(message.contains("unknown-feature"), "{message}");
        assert!(runner.invocations.is_empty());
    }

    #[test]
    fn incremental_run_rejects_legacy_conflict_even_with_no_affected_packages() {
        let (_root, metadata) = workspace_with_std_metadata(&[(
            "starry",
            r#"
[package.metadata.axbuild]
std_test_features = ["render"]

[[package.metadata.axbuild.std_test_profiles]]
name = "current"
features = ["render"]
"#,
        )]);
        let mut runner = FakeCargoRunner::succeeding();
        let selection = IncrementalPackageSelection::Packages {
            changed: Vec::new(),
            affected: Vec::new(),
        };

        let error = run_std_tests_with_selection(&metadata, &mut runner, |packages| {
            select_std_packages(packages, &selection)
        })
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("Cargo.toml"), "{message}");
        assert!(message.contains("std_test_features"), "{message}");
        assert!(runner.invocations.is_empty());
    }

    #[test]
    fn std_test_runner_collects_all_failures() {
        let root = PathBuf::from("/tmp/workspace");
        let profiles = parse_std_profiles(
            &serde_json::json!([
                {"name": "render", "features": ["render"]},
                {"name": "default"},
            ]),
            |feature| feature == "render",
        )
        .unwrap();
        let configured = CargoTestInvocation::for_profile("gamma", &profiles[0]);
        let default = default_invocation("gamma");
        assert_eq!(
            configured.args(),
            ["test", "-p", "gamma", "--features", "render"]
        );
        let mut runner = FakeCargoRunner::succeeding()
            .with_status(default_invocation("alpha"), false)
            .with_status(configured.clone(), false);

        let packages = [
            StdTestPackage {
                name: "alpha".into(),
                profiles: vec![default_profile()],
            },
            StdTestPackage {
                name: "beta".into(),
                profiles: vec![default_profile()],
            },
            StdTestPackage {
                name: "gamma".into(),
                profiles,
            },
        ];
        let failed = run_std_tests(&mut runner, &root, &packages).unwrap();

        assert_eq!(failed, vec!["alpha", "gamma"]);
        assert_eq!(
            runner
                .invocations
                .into_iter()
                .map(|(_, invocation)| invocation)
                .collect::<Vec<_>>(),
            [
                default_invocation("alpha"),
                default_invocation("beta"),
                configured,
                default,
            ]
        );
    }

    #[test]
    fn profile_invocation_contains_only_real_feature_selection() {
        let profiles = parse_std_profiles(
            &serde_json::json!([
                {"name": "render-only", "no_default_features": true, "features": ["render"]},
            ]),
            |feature| feature == "render",
        )
        .unwrap();

        assert_eq!(
            CargoTestInvocation::for_profile("alpha", &profiles[0]).args(),
            [
                "test",
                "-p",
                "alpha",
                "--no-default-features",
                "--features",
                "render"
            ]
        );
    }

    #[test]
    fn rejects_ambiguous_or_malformed_profile_declarations() {
        use serde_json::json;

        for (value, expected_error) in [
            (json!([]), "nonempty array"),
            (json!([{"features": ["render"]}]), "missing field `name`"),
            (json!([{"name": " "}]), "nonempty, trimmed name"),
            (
                json!([{"name": "only", "default_features": false}]),
                "unknown field",
            ),
            (
                json!([{"name": "same"}, {"name": "same"}]),
                "duplicate profile name `same`",
            ),
            (
                json!([{"name": "only", "features": ["render", "render"]}]),
                "duplicate feature `render`",
            ),
            (
                json!([
                    {"name": "first", "features": ["render", "vfs"]},
                    {"name": "second", "features": ["vfs", "render"]},
                ]),
                "profile `second` duplicates an earlier Cargo feature combination",
            ),
        ] {
            let error = parse_std_profiles(&value, |feature| matches!(feature, "render" | "vfs"))
                .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(expected_error), "{message}");
        }
    }

    #[test]
    fn cargo_output_counts_running_test_cases() {
        let output = b"running 3 tests\nrunning 1 test\nrunning 0 tests\n";

        assert_eq!(count_test_cases(output), 4);
    }

    #[test]
    fn zero_test_profile_is_rejected() {
        let root = PathBuf::from("/tmp/workspace");
        let invocation = default_invocation("alpha");
        let mut runner = FakeCargoRunner {
            results: HashMap::from([(
                invocation.clone(),
                CargoRunOutput {
                    success: true,
                    tests_run: 0,
                },
            )]),
            invocations: Vec::new(),
        };

        let failed = run_std_tests(
            &mut runner,
            &root,
            &[StdTestPackage {
                name: "alpha".into(),
                profiles: vec![default_profile()],
            }],
        )
        .unwrap();

        assert_eq!(failed, vec!["alpha"]);
        assert_eq!(runner.invocations, vec![(root, invocation)]);
    }

    #[test]
    fn cargo_execution_failures_do_not_stop_later_profiles() {
        let root = PathBuf::from("/tmp/workspace");
        let profiles = [
            PackageFeatureProfile {
                name: "first".into(),
                no_default_features: false,
                features: vec!["example-feature".into()],
            },
            PackageFeatureProfile {
                name: "second".into(),
                no_default_features: true,
                features: Vec::new(),
            },
        ];
        let failed_invocation = CargoTestInvocation::for_profile("alpha", &profiles[0]);
        let later_invocation = CargoTestInvocation::for_profile("alpha", &profiles[1]);
        let mut runner = FakeCargoRunner::succeeding().with_status(failed_invocation, false);

        assert!(!run_feature_profiles(&mut runner, &root, "alpha", &profiles).unwrap());
        assert_eq!(runner.invocations.last().unwrap().1, later_invocation);
    }

    const DEFAULT_PROFILE: &str = r#"
[[package.metadata.axbuild.std_test_profiles]]
name = "default"
"#;

    fn workspace_with_std_metadata(members: &[(&str, &str)]) -> (tempfile::TempDir, Metadata) {
        let root = tempfile::tempdir().unwrap();
        let manifest = root.path().join("Cargo.toml");
        let names: Vec<_> = members.iter().map(|(name, _)| name).collect();
        fs::write(
            &manifest,
            format!("[workspace]\nmembers = {names:?}\nresolver = \"3\"\n"),
        )
        .unwrap();
        for (name, metadata) in members {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \
                     \"2024\"\n[lib]\npath = \"lib.rs\"\n[features]\nrender = []\nhost-test = \
                     []\n{metadata}\n"
                ),
            )
            .unwrap();
            fs::write(dir.join("lib.rs"), "").unwrap();
        }
        let metadata = crate::context::workspace_metadata_root_manifest(&manifest).unwrap();
        (root, metadata)
    }

    fn default_invocation(package: &str) -> CargoTestInvocation {
        CargoTestInvocation::for_profile(package, &default_profile())
    }

    fn default_profile() -> PackageFeatureProfile {
        PackageFeatureProfile {
            name: "default".into(),
            no_default_features: false,
            features: Vec::new(),
        }
    }

    struct FakeCargoRunner {
        results: HashMap<CargoTestInvocation, CargoRunOutput>,
        invocations: Vec<(PathBuf, CargoTestInvocation)>,
    }

    impl FakeCargoRunner {
        fn succeeding() -> Self {
            Self {
                results: HashMap::new(),
                invocations: Vec::new(),
            }
        }

        fn with_status(mut self, invocation: CargoTestInvocation, success: bool) -> Self {
            self.results.insert(
                invocation,
                CargoRunOutput {
                    success,
                    tests_run: 1,
                },
            );
            self
        }
    }

    impl CargoRunner for FakeCargoRunner {
        fn run(
            &mut self,
            workspace_root: &Path,
            invocation: &CargoTestInvocation,
        ) -> anyhow::Result<CargoRunOutput> {
            self.invocations
                .push((workspace_root.to_path_buf(), invocation.clone()));
            Ok(self
                .results
                .get(invocation)
                .cloned()
                .unwrap_or(CargoRunOutput {
                    success: true,
                    tests_run: 1,
                }))
        }
    }
}
