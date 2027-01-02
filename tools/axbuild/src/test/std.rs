use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use cargo_metadata::{Metadata, Package};
use clap::Args;
use serde::Deserialize;
use serde_json::Value;

use crate::support::{git::IncrementalPackageSelection, process::run_cargo_output};

const STD_CRATES_CSV: &str = "tools/ci/std_crates.csv";
#[derive(Args, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StdTestArgs {
    /// Run std tests only for workspace packages affected since the git ref
    #[arg(long, value_name = "REF")]
    pub(crate) since: Option<String>,
    /// Fall back to the full std test whitelist when `--since` is empty or unavailable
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

struct StdCatalog {
    csv_path: PathBuf,
    packages: Vec<String>,
    profiles: HashMap<String, Vec<PackageFeatureProfile>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CargoTestInvocation {
    package: String,
    no_default_features: bool,
    features: Vec<String>,
}

impl CargoTestInvocation {
    fn default_for(package: &str) -> Self {
        Self {
            package: package.to_owned(),
            no_default_features: false,
            features: Vec::new(),
        }
    }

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
    select: impl FnOnce(Vec<String>) -> Vec<String>,
) -> anyhow::Result<()> {
    let workspace_root = metadata.workspace_root.as_std_path();
    let catalog = load_std_catalog(metadata)?;
    let packages = select(catalog.packages);

    println!(
        "running std tests for {} package(s) from {}",
        packages.len(),
        catalog.csv_path.display()
    );
    if packages.is_empty() {
        println!("no affected std test packages selected");
        return Ok(());
    }

    let failed = run_std_tests(runner, workspace_root, &packages, &catalog.profiles)?;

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

fn load_std_catalog(metadata: &Metadata) -> anyhow::Result<StdCatalog> {
    let csv_path = metadata.workspace_root.as_std_path().join(STD_CRATES_CSV);
    let workspace: HashMap<_, _> = metadata
        .workspace_packages()
        .into_iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    let known_packages = workspace.keys().map(|name| (*name).to_owned()).collect();
    let packages = load_std_crates(&csv_path, &known_packages)?;
    let mut profiles = HashMap::new();
    for name in &packages {
        let package = workspace[name.as_str()];
        if let Some(declared) = declared_profiles(package)? {
            profiles.insert(name.clone(), declared);
        }
    }
    Ok(StdCatalog {
        csv_path,
        packages,
        profiles,
    })
}

fn load_std_crates(
    csv_path: &Path,
    known_packages: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let contents = fs::read_to_string(csv_path)
        .with_context(|| format!("failed to read {}", csv_path.display()))?;
    parse_std_crates_csv(&contents, known_packages)
        .with_context(|| format!("invalid std crate list {}", csv_path.display()))
}

fn parse_std_crates_csv(
    contents: &str,
    known_packages: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let mut lines = contents.lines().enumerate().filter_map(|(idx, raw)| {
        let line = raw.trim();
        (!line.is_empty()).then_some((idx + 1, line))
    });

    let Some((header_line, header)) = lines.next() else {
        bail!("std crate csv is empty")
    };
    let header = header.trim_start_matches('\u{feff}');
    if header != "package" {
        bail!(
            "invalid header at line {}: expected `package`, found `{}`",
            header_line,
            header
        );
    }

    let mut packages = Vec::new();
    let mut seen = HashSet::new();
    for (line_no, package) in lines {
        if !known_packages.contains(package) {
            bail!(
                "unknown workspace package `{}` at line {}",
                package,
                line_no
            );
        }
        if !seen.insert(package.to_owned()) {
            bail!("duplicate package `{}` at line {}", package, line_no);
        }
        packages.push(package.to_owned());
    }

    Ok(packages)
}

fn declared_profiles(package: &Package) -> anyhow::Result<Option<Vec<PackageFeatureProfile>>> {
    let Some(axbuild) = package.metadata.get("axbuild") else {
        return Ok(None);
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
        let mut features = HashSet::new();
        for feature in &profile.features {
            if !is_feature(feature) {
                bail!("profile `{name}` selects unknown feature `{feature}`");
            }
            if !features.insert(feature) {
                bail!("profile `{name}` selects duplicate feature `{feature}`");
            }
        }
    }
    Ok(profiles)
}

fn select_std_test_packages(
    args: &StdTestArgs,
    metadata: &Metadata,
    all_packages: Vec<String>,
) -> Vec<String> {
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
                    "incremental std test selection fell back to the full whitelist: {reason}"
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
    mut packages: Vec<String>,
    selection: &IncrementalPackageSelection,
) -> Vec<String> {
    let IncrementalPackageSelection::Packages { affected, .. } = selection else {
        return packages;
    };
    let affected = affected.iter().map(String::as_str).collect::<HashSet<_>>();
    packages.retain(|package| affected.contains(package.as_str()));
    packages
}

fn run_std_tests<R: CargoRunner>(
    runner: &mut R,
    workspace_root: &Path,
    packages: &[String],
    configured: &HashMap<String, Vec<PackageFeatureProfile>>,
) -> anyhow::Result<Vec<String>> {
    let mut failed = Vec::new();

    for (index, package) in packages.iter().enumerate() {
        let passed = if let Some(profiles) = configured.get(package) {
            println!(
                "[{}/{}] running {} std test profile(s) for {}",
                index + 1,
                packages.len(),
                profiles.len(),
                package
            );
            run_feature_profiles(runner, workspace_root, package, profiles)?
        } else {
            let invocation = CargoTestInvocation::default_for(package);
            println!(
                "[{}/{}] cargo {}",
                index + 1,
                packages.len(),
                invocation.args().join(" ")
            );
            let output = runner.run(workspace_root, &invocation)?;
            output.success && output.tests_run > 0
        };

        if passed {
            println!("ok: {}", package);
        } else {
            eprintln!("failed: {}", package);
            failed.push(package.clone());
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
    use super::*;

    #[test]
    fn parses_valid_std_csv() {
        let packages =
            parse_std_crates_csv("package\nax-api\nax-plat\n", &known_packages()).unwrap();

        assert_eq!(packages, vec!["ax-api".to_string(), "ax-plat".to_string()]);
    }

    #[test]
    fn incremental_selection_keeps_affected_whitelist_order() {
        let packages = ["ax-api", "ax-plat", "ax-task"]
            .map(str::to_string)
            .to_vec();
        let selection = IncrementalPackageSelection::Packages {
            changed: vec!["ax-task".to_string()],
            affected: vec!["ax-task".to_string(), "ax-api".to_string()],
        };

        let selected = select_std_packages(packages, &selection);

        assert_eq!(selected, vec!["ax-api".to_string(), "ax-task".to_string()]);
    }

    #[test]
    fn full_run_rejects_invalid_std_profile_before_execution() {
        let (_root, metadata) = workspace_with_std_metadata(
            "alpha",
            r#"
[[package.metadata.axbuild.std_test_profiles]]
name = "invalid"
features = ["unknown-feature"]
"#,
        );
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
        let (_root, metadata) = workspace_with_std_metadata(
            "starry",
            r#"
[package.metadata.axbuild]
std_test_features = ["render"]

[[package.metadata.axbuild.std_test_profiles]]
name = "current"
features = ["render"]
"#,
        );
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
    fn rejects_unknown_package() {
        let err = parse_std_crates_csv("package\nunknown\n", &known_packages()).unwrap_err();

        assert!(
            err.to_string()
                .contains("unknown workspace package `unknown`")
        );
    }

    #[test]
    fn std_test_runner_collects_all_failures() {
        let root = PathBuf::from("/tmp/workspace");
        let packages = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
        let profiles = parse_std_profiles(
            &serde_json::json!([
                {"name": "render", "features": ["render"]},
                {"name": "default"},
            ]),
            |feature| feature == "render",
        )
        .unwrap();
        let configured = CargoTestInvocation::for_profile("gamma", &profiles[0]);
        let default = CargoTestInvocation::default_for("gamma");
        assert_eq!(
            configured.args(),
            ["test", "-p", "gamma", "--features", "render"]
        );
        let mut runner = FakeCargoRunner::succeeding()
            .with_status(CargoTestInvocation::default_for("alpha"), false)
            .with_status(configured.clone(), false);

        let overrides = HashMap::from([("gamma".to_owned(), profiles)]);
        let failed = run_std_tests(&mut runner, &root, &packages, &overrides).unwrap();

        assert_eq!(failed, vec!["alpha", "gamma"]);
        assert_eq!(
            runner
                .invocations
                .into_iter()
                .map(|(_, invocation)| invocation)
                .collect::<Vec<_>>(),
            [
                CargoTestInvocation::default_for("alpha"),
                CargoTestInvocation::default_for("beta"),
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
        ] {
            let error = parse_std_profiles(&value, |feature| feature == "render").unwrap_err();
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
        let profiles = vec![PackageFeatureProfile {
            name: "explicit-default".into(),
            no_default_features: false,
            features: Vec::new(),
        }];
        let invocation = CargoTestInvocation::for_profile("alpha", &profiles[0]);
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
            &["alpha".to_owned()],
            &HashMap::from([("alpha".to_owned(), profiles)]),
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

    fn known_packages() -> HashSet<String> {
        HashSet::from(["ax-api".to_string(), "ax-plat".to_string()])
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

    fn workspace_with_std_metadata(
        package: &str,
        package_metadata: &str,
    ) -> (tempfile::TempDir, Metadata) {
        let root = tempfile::tempdir().unwrap();
        let manifest = root.path().join("Cargo.toml");
        fs::write(
            &manifest,
            format!(
                "[package]\nname = {package:?}\nversion = \"0.1.0\"\nedition = \
                 \"2024\"\n[lib]\npath = \"lib.rs\"\n[features]\nrender = \
                 []\n{package_metadata}\n[workspace]\n"
            ),
        )
        .unwrap();
        fs::write(root.path().join("lib.rs"), "").unwrap();
        let csv = root.path().join(STD_CRATES_CSV);
        fs::create_dir_all(csv.parent().unwrap()).unwrap();
        fs::write(csv, format!("package\n{package}\n")).unwrap();
        let metadata = crate::context::workspace_metadata_root_manifest(&manifest).unwrap();
        (root, metadata)
    }
}
