use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
};

use anyhow::{Context, bail, ensure};
use clap::{Args, Subcommand};
use serde::Deserialize;

use crate::support::process::ProcessExt;

const CHECKS_DIR: &str = ".github/ci/checks";
const RUNNER_PROFILES_PATH: &str = ".github/ci/runner-profiles.toml";
// Keep in sync with tools/ci/ci_plan.py and tools/ci/ci_runner_profiles.py.
const SCHEMA_VERSION: u32 = 3;
// Mirrors `GLOBAL_DEFAULT_RUNNER` in tools/ci/ci_runner_profiles.py.
const DEFAULT_RUNNER: &str = "ubuntu-base";

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Run selected CI checks sequentially
    Test(TestArgs),
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestArgs {
    /// Select a regular manifest or group, `all` (default: regular checks), or `benchmarks`
    #[arg(long, value_name = "GROUP", conflicts_with = "manifests")]
    pub(crate) group: Option<String>,

    /// Select a manifest under .github/ci/checks, including nightly manifests (repeatable)
    #[arg(long = "manifest", value_name = "FILE")]
    pub(crate) manifests: Vec<String>,

    /// Include self-hosted checks that require physical board hardware
    #[arg(long)]
    pub(crate) include_board: bool,
}

// Mirrors SUPPORTED_PHASES in tools/ci/ci_plan.py.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Static,
    Test,
    StarryApps,
    Benchmark,
    Nightly,
}

#[derive(Debug)]
struct Manifest {
    phase: Phase,
    path: PathBuf,
    stem: String,
    group: String,
    checks: Vec<Check>,
}

#[derive(Debug)]
struct Check {
    id: String,
    name: String,
    command: String,
    group: String,
    runner: String,
}

#[derive(Debug)]
struct SelectedCheck {
    id: String,
    name: String,
    command: String,
    group: String,
}

#[derive(Debug)]
struct SkippedBoardCheck {
    id: String,
    runner: String,
}

#[derive(Debug, Default)]
struct Selection {
    selected: Vec<SelectedCheck>,
    skipped_board: Vec<SkippedBoardCheck>,
}

#[derive(Debug, Deserialize)]
struct ManifestDocument {
    phase: Phase,
    schema_version: u32,
    group: String,
    #[serde(default)]
    default_runner: Option<String>,
    #[serde(default)]
    check: Vec<CheckDocument>,
}

#[derive(Debug, Deserialize)]
struct CheckDocument {
    id: String,
    name: String,
    command: Option<String>,
    #[serde(default)]
    suite: Vec<crate::test::suite::CiSuite>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    runner: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunnerProfilesDocument {
    schema_version: u32,
    profile: BTreeMap<String, RunnerProfile>,
}

#[derive(Debug, Deserialize)]
struct RunnerProfile {
    runs_on: Vec<String>,
}

impl RunnerProfile {
    fn requires_board(&self) -> bool {
        self.runs_on.iter().any(|label| label == "board")
    }
}

pub(crate) fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Test(args) => run_test_command(&args),
    }
}

fn run_test_command(args: &TestArgs) -> anyhow::Result<()> {
    let workspace_root = crate::context::workspace_root_path()?;
    run_test_in(&workspace_root, args)
}

fn run_test_in(workspace_root: &Path, args: &TestArgs) -> anyhow::Result<()> {
    let profiles = load_runner_profiles(&workspace_root.join(RUNNER_PROFILES_PATH))?;
    let manifests = load_manifests(&workspace_root.join(CHECKS_DIR))?;
    let selection = select_checks(&manifests, &profiles, args)?;

    if !selection.skipped_board.is_empty() {
        eprintln!(
            "skipping {} physical-board CI check(s); pass --include-board to run them:",
            selection.skipped_board.len()
        );
        for check in &selection.skipped_board {
            eprintln!("  - {} (runner: {})", check.id, check.runner);
        }
    }

    let total = selection.selected.len();
    println!(
        "running {total} CI check(s) from {}",
        workspace_root.join(CHECKS_DIR).display()
    );
    for (index, check) in selection.selected.iter().enumerate() {
        println!(
            "[{}/{}] {} / {}: {}",
            index + 1,
            total,
            check.group,
            check.id,
            check.name
        );

        let mut command = ProcessCommand::new("bash");
        command.current_dir(workspace_root).args([
            "-e",
            "-o",
            "pipefail",
            "-c",
            check.command.as_str(),
        ]);
        command
            .exec()
            .with_context(|| format!("CI check '{}' failed", check.id))?;
    }

    println!("all {total} CI check(s) passed");
    Ok(())
}

fn load_runner_profiles(path: &Path) -> anyhow::Result<BTreeMap<String, RunnerProfile>> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("failed to read CI runner profiles {}", path.display()))?;
    let document: RunnerProfilesDocument = toml::from_str(&source)
        .with_context(|| format!("failed to parse CI runner profiles {}", path.display()))?;
    ensure!(
        document.schema_version == SCHEMA_VERSION,
        "{} must declare schema_version = {SCHEMA_VERSION}",
        path.display()
    );
    ensure!(
        !document.profile.is_empty(),
        "{} must define at least one runner profile",
        path.display()
    );
    for (name, profile) in &document.profile {
        ensure!(
            !name.trim().is_empty(),
            "{} must not define an empty runner profile name",
            path.display()
        );
        ensure!(
            !profile.runs_on.is_empty(),
            "{} profile `{name}` must declare at least one runs_on label",
            path.display()
        );
    }
    Ok(document.profile)
}

fn load_manifests(checks_dir: &Path) -> anyhow::Result<Vec<Manifest>> {
    let entries = fs::read_dir(checks_dir)
        .with_context(|| format!("failed to read CI check directory {}", checks_dir.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry
            .with_context(|| format!("failed to read an entry in {}", checks_dir.display()))?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "toml") {
            paths.push(path);
        }
    }
    paths.sort();
    ensure!(
        !paths.is_empty(),
        "{} must contain at least one TOML check manifest",
        checks_dir.display()
    );
    paths.iter().map(|path| load_manifest(path)).collect()
}

fn load_manifest(path: &Path) -> anyhow::Result<Manifest> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("failed to read CI check manifest {}", path.display()))?;
    let document: ManifestDocument = toml::from_str(&source)
        .with_context(|| format!("failed to parse CI check manifest {}", path.display()))?;
    ensure!(
        document.schema_version == SCHEMA_VERSION,
        "{} must declare schema_version = {SCHEMA_VERSION}",
        path.display()
    );

    let group = document.group.trim().to_owned();
    ensure!(
        !group.is_empty(),
        "{} must declare a non-empty group",
        path.display()
    );
    let default_runner = document
        .default_runner
        .map(|runner| runner.trim().to_owned())
        .unwrap_or_else(|| DEFAULT_RUNNER.to_owned());
    ensure!(
        !default_runner.is_empty(),
        "{} must declare a non-empty default_runner",
        path.display()
    );
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("CI check manifest path must have a UTF-8 file stem")?
        .to_owned();
    ensure!(
        !document.check.is_empty(),
        "{} must contain at least one [[check]] entry",
        path.display()
    );

    let mut checks = Vec::with_capacity(document.check.len());
    for (index, raw) in document.check.into_iter().enumerate() {
        ensure!(
            !raw.id.trim().is_empty(),
            "{} check {} must declare a non-empty id",
            path.display(),
            index + 1
        );
        let name = raw.name.trim().to_owned();
        ensure!(
            !name.is_empty(),
            "{} check `{}` must declare a non-empty name",
            path.display(),
            raw.id
        );
        let command = match raw.command {
            Some(command) => command.trim().to_owned(),
            None => crate::test::suite::CiSuite::local_command(&raw.suite)
                .with_context(|| format!("{} check `{}`", path.display(), raw.id))?,
        };
        ensure!(
            !command.is_empty(),
            "{} check `{}` must declare a non-empty command",
            path.display(),
            raw.id
        );
        let check_group = raw
            .group
            .map(|value| value.trim().to_owned())
            .unwrap_or_else(|| group.clone());
        ensure!(
            !check_group.is_empty(),
            "{} check `{}` must declare a non-empty group",
            path.display(),
            raw.id
        );
        let runner = raw
            .runner
            .map(|value| value.trim().to_owned())
            .unwrap_or_else(|| default_runner.clone());
        ensure!(
            !runner.is_empty(),
            "{} check `{}` must declare a non-empty runner",
            path.display(),
            raw.id
        );
        checks.push(Check {
            id: raw.id,
            name,
            command,
            group: check_group,
            runner,
        });
    }

    Ok(Manifest {
        phase: document.phase,
        path: path.to_path_buf(),
        stem,
        group,
        checks,
    })
}

fn select_checks(
    manifests: &[Manifest],
    profiles: &BTreeMap<String, RunnerProfile>,
    args: &TestArgs,
) -> anyhow::Result<Selection> {
    ensure!(
        args.group.is_none() || args.manifests.is_empty(),
        "--group and --manifest cannot be combined"
    );
    let manifest_filter = resolve_manifest_filter(manifests, &args.manifests)?;
    let group_filter = match args.group.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            ensure!(!trimmed.is_empty(), "--group must not be empty");
            let normalized = normalize_name(trimmed);
            ensure!(
                !normalized.is_empty(),
                "--group must contain at least one alphanumeric character"
            );
            (normalized != "all").then_some(normalized)
        }
        None => None,
    };
    let group = group_filter.as_deref();
    let mut selection = Selection::default();

    for manifest in manifests {
        let manifest_key = normalize_name(&manifest.stem);
        let select_whole = match (&manifest_filter, &manifest.phase, group) {
            (Some(filters), ..) if filters.contains(&manifest_key) => true,
            (Some(_), ..) | (_, Phase::Nightly, _) => continue,
            (_, Phase::Benchmark, Some("benchmarks")) => true,
            (_, Phase::Benchmark, _) | (_, _, Some("benchmarks")) => continue,
            (_, _, None) => true,
            (_, _, Some(key)) => key == manifest_key || key == normalize_name(&manifest.group),
        };
        for check in &manifest.checks {
            if !select_whole && group.is_some_and(|key| normalize_name(&check.group) != key) {
                continue;
            }

            let profile = profiles.get(&check.runner).with_context(|| {
                format!(
                    "{}: check '{}' references unknown runner profile '{}'",
                    manifest.path.display(),
                    check.id,
                    check.runner
                )
            })?;
            if profile.requires_board() && !args.include_board {
                selection.skipped_board.push(SkippedBoardCheck {
                    id: check.id.clone(),
                    runner: check.runner.clone(),
                });
                continue;
            }
            selection.selected.push(SelectedCheck {
                id: check.id.clone(),
                name: check.name.clone(),
                command: check.command.clone(),
                group: check.group.clone(),
            });
        }
    }

    if selection.selected.is_empty() {
        if !selection.skipped_board.is_empty() {
            bail!(
                "no runnable CI checks selected; {} physical-board check(s) were skipped (pass \
                 --include-board to run them)",
                selection.skipped_board.len()
            );
        }
        if let Some(group) = args.group.as_deref() {
            bail!(
                "no CI checks match group `{group}`; available selectors: {}",
                available_selectors(manifests)
            );
        }
        if !args.manifests.is_empty() {
            bail!("the selected CI check manifests contain no checks");
        }
        bail!("no CI checks selected");
    }

    Ok(selection)
}

fn resolve_manifest_filter(
    manifests: &[Manifest],
    requested: &[String],
) -> anyhow::Result<Option<BTreeSet<String>>> {
    if requested.is_empty() {
        return Ok(None);
    }
    let available: BTreeSet<_> = manifests
        .iter()
        .map(|manifest| normalize_name(&manifest.stem))
        .collect();
    let manifest_names = manifests
        .iter()
        .map(|manifest| manifest.stem.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut selected = BTreeSet::new();
    for raw in requested {
        let trimmed = raw.trim();
        ensure!(!trimmed.is_empty(), "--manifest must not be empty");
        let key = manifest_file_key(trimmed);
        ensure!(
            !key.is_empty(),
            "manifest selector `{raw}` must contain a file name"
        );
        ensure!(
            available.contains(&key),
            "unknown CI check manifest `{raw}`; available manifests: {manifest_names}"
        );
        selected.insert(key);
    }
    Ok(Some(selected))
}

fn available_selectors(manifests: &[Manifest]) -> String {
    let mut selectors = BTreeSet::new();
    for manifest in manifests {
        match manifest.phase {
            Phase::Nightly => continue,
            Phase::Benchmark => {
                selectors.insert("benchmarks".to_owned());
                continue;
            }
            _ => {}
        }
        selectors.insert(manifest.stem.clone());
        selectors.insert(manifest.group.clone());
        for check in &manifest.checks {
            selectors.insert(check.group.clone());
        }
    }
    selectors.into_iter().collect::<Vec<_>>().join(", ")
}

fn manifest_file_key(value: &str) -> String {
    let file_name = Path::new(value)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(value);
    let stem = file_name.strip_suffix(".toml").unwrap_or(file_name);
    normalize_name(stem)
}

fn normalize_name(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write_test_catalog() -> (
        tempfile::TempDir,
        BTreeMap<String, RunnerProfile>,
        Vec<Manifest>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let ci_dir = temp.path().join(".github/ci");
        let checks_dir = ci_dir.join("checks");
        fs::create_dir_all(&checks_dir).unwrap();
        fs::write(
            ci_dir.join("runner-profiles.toml"),
            r#"
schema_version = 3

[profile.ubuntu-base]
runs_on = ["ubuntu-latest"]

[profile.qcs]
runs_on = ["self-hosted", "linux", "qcs"]

[profile.board]
runs_on = ["self-hosted", "linux", "board"]
"#,
        )
        .unwrap();
        fs::write(
            checks_dir.join("arceos.toml"),
            r#"
schema_version = 3
phase = "test"
group = "ArceOS"
default_runner = "qcs"

[[check]]
id = "qemu-check"
name = "QEMU check"
command = '''
echo first
echo second
'''

[[check]]
id = "board-check"
name = "Board check"
runner = "board"
[[check.suite]]
kind = "arceos-board"
board = "example"
resource = "lab"
"#,
        )
        .unwrap();
        fs::write(
            checks_dir.join("benchmarks.toml"),
            r#"
schema_version = 3
phase = "benchmark"
group = "Benchmarks"
default_runner = "qcs"

[[check]]
id = "bench-qemu"
group = "Starry Apps"
name = "Benchmark check"
command = "echo bench"
"#,
        )
        .unwrap();

        for (file, phase, group, id) in [
            ("arceos-nightly", "nightly", "ArceOS", "stress"),
            ("starry-apps", "starry_apps", "Starry Apps", "app"),
        ] {
            fs::write(
                checks_dir.join(format!("{file}.toml")),
                format!(
                    r#"
schema_version = 3
phase = "{phase}"
group = "{group}"

[[check]]
id = "{id}"
name = "{id}"
command = "echo {id}"
"#
                ),
            )
            .unwrap();
        }

        let profiles = load_runner_profiles(&ci_dir.join("runner-profiles.toml")).unwrap();
        let manifests = load_manifests(&checks_dir).unwrap();
        (temp, profiles, manifests)
    }

    #[test]
    fn loads_manifest_commands_and_board_runner_metadata() {
        let (_temp, profiles, manifests) = write_test_catalog();

        let arceos = manifests
            .iter()
            .find(|manifest| manifest.stem == "arceos")
            .unwrap();
        assert_eq!(arceos.group, "ArceOS");
        assert_eq!(arceos.checks[0].command, "echo first\necho second");
        assert_eq!(arceos.checks[1].runner, "board");
        assert_eq!(
            arceos.checks[1].command,
            "cargo xtask test board --os arceos --board example --resource lab --tier main"
        );
        assert!(profiles.get("board").unwrap().requires_board());
        assert!(!profiles.get("qcs").unwrap().requires_board());
    }

    #[test]
    fn group_selection_skips_board_checks_unless_requested() {
        let (_temp, profiles, manifests) = write_test_catalog();
        let mut args = TestArgs {
            group: Some("arceos".to_owned()),
            manifests: Vec::new(),
            include_board: false,
        };

        let selection = select_checks(&manifests, &profiles, &args).unwrap();
        assert_eq!(
            selection
                .selected
                .iter()
                .map(|check| check.id.as_str())
                .collect::<Vec<_>>(),
            vec!["qemu-check"]
        );
        assert_eq!(selection.skipped_board.len(), 1);
        assert_eq!(selection.skipped_board[0].id, "board-check");

        args.include_board = true;
        let selection = select_checks(&manifests, &profiles, &args).unwrap();
        assert_eq!(
            selection
                .selected
                .iter()
                .map(|check| check.id.as_str())
                .collect::<Vec<_>>(),
            vec!["qemu-check", "board-check"]
        );
        assert!(selection.skipped_board.is_empty());
    }

    #[test]
    fn selection_keeps_special_phases_opt_in() {
        let (_temp, profiles, manifests) = write_test_catalog();
        for (group, expected) in [
            (None, vec!["qemu-check", "app"]),
            (Some("all"), vec!["qemu-check", "app"]),
            (Some("arceos"), vec!["qemu-check"]),
            (Some("starry-apps"), vec!["app"]),
            (Some("benchmarks"), vec!["bench-qemu"]),
        ] {
            let args = TestArgs {
                group: group.map(str::to_owned),
                manifests: Vec::new(),
                include_board: false,
            };
            let selection = select_checks(&manifests, &profiles, &args).unwrap();
            let ids: Vec<_> = selection
                .selected
                .iter()
                .map(|check| check.id.as_str())
                .collect();
            assert_eq!(ids, expected, "group: {group:?}");
        }
    }

    #[test]
    fn failed_pipeline_stops_the_script_and_remaining_checks() {
        let (temp, ..) = write_test_catalog();
        fs::write(
            temp.path().join(CHECKS_DIR).join("failure.toml"),
            r#"
schema_version = 3
phase = "test"
group = "Failure"

[[check]]
id = "first"
name = "Failing pipeline"
command = "echo started > started; false | true; echo continued > continued"

[[check]]
id = "second"
name = "Must not run"
command = "echo second > second"
"#,
        )
        .unwrap();
        let args = TestArgs {
            group: None,
            manifests: vec!["failure.toml".to_owned()],
            include_board: false,
        };
        let error = run_test_in(temp.path(), &args).unwrap_err();
        assert!(error.to_string().contains("CI check 'first' failed"));
        assert!(temp.path().join("started").exists());
        assert!(!temp.path().join("continued").exists());
        assert!(!temp.path().join("second").exists());
    }

    #[test]
    fn manifest_selection_accepts_file_names_and_rejects_unknown_names() {
        let (_temp, profiles, manifests) = write_test_catalog();

        let selection = select_checks(
            &manifests,
            &profiles,
            &TestArgs {
                group: None,
                manifests: vec!["arceos-nightly.toml".to_owned(), "benchmarks".to_owned()],
                include_board: false,
            },
        )
        .unwrap();
        assert_eq!(selection.selected.len(), 2);
        assert_eq!(selection.selected[0].id, "stress");
        assert_eq!(selection.selected[1].id, "bench-qemu");

        let error = select_checks(
            &manifests,
            &profiles,
            &TestArgs {
                group: None,
                manifests: vec!["missing.toml".to_owned()],
                include_board: false,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown CI check manifest"));
    }
}
