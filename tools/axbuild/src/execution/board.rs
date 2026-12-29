use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, anyhow, bail, ensure};
use serde::Deserialize;

use crate::execution::qemu;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoardRuntimeConfig {
    pub(crate) case_dir: PathBuf,
    pub(crate) board_name: String,
    pub(crate) config_path: PathBuf,
}

impl BoardRuntimeConfig {
    pub(crate) fn resolve_build_info(
        self,
        test_group_dir: &Path,
        suite_name: &str,
    ) -> anyhow::Result<BoardCaseBuildInfo> {
        let wrapper =
            qemu::nearest_build_wrapper(test_group_dir, &self.case_dir, suite_name, "board")?;
        Ok(BoardCaseBuildInfo {
            name: qemu::case_name_from_wrapper(test_group_dir, &wrapper, &self.case_dir)?,
            board_name: self.board_name,
            build_config_path: wrapper.build_config_path,
            board_test_config_path: self.config_path,
            required_env: load_board_test_required_env(&self.case_dir)?,
        })
    }
}

pub(crate) trait BoardTestGroupInfo {
    fn name(&self) -> &str;
    fn board_name(&self) -> &str;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoardCaseBuildInfo {
    pub(crate) name: String,
    pub(crate) board_name: String,
    pub(crate) build_config_path: PathBuf,
    pub(crate) board_test_config_path: PathBuf,
    pub(crate) required_env: Vec<String>,
}

impl BoardCaseBuildInfo {
    /// Test layouts may declare a board as either board/<model> or board-<model>.
    /// A case suffix in the runtime filename would create a second board selector.
    pub(crate) fn validate_board_selector(&self, suite: &Path) -> anyhow::Result<()> {
        let mut parts = self.board_test_config_path.strip_prefix(suite)?.iter();
        let model = match parts.next().and_then(|part| part.to_str()) {
            Some("board") => parts.next().and_then(|part| part.to_str()),
            Some(dir) => dir.strip_prefix("board-"),
            None => None,
        };
        if let Some(model) = model {
            ensure!(
                !self
                    .board_name
                    .strip_prefix(model)
                    .is_some_and(|tail| tail.starts_with('-')),
                "invalid board selector in {}: use board-{model}.toml and select the case with \
                 --test-case",
                self.board_test_config_path.display()
            );
        }
        Ok(())
    }
}

const BOARD_TEST_REQUIREMENTS_FILE: &str = "requirements.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoardTestRequirements {
    #[serde(default)]
    required_env: Vec<String>,
    /// Explicitly verified lifetime contract for sharing one Starry boot.
    #[serde(default)]
    shared_boot: bool,
    /// Opt in selected runtime variants without enabling other board workflows.
    #[serde(default)]
    shared_boot_selectors: Vec<String>,
}

pub(crate) fn labeled_board_cases<T: BoardTestGroupInfo>(groups: Vec<T>) -> Vec<(String, String)> {
    groups
        .into_iter()
        .map(|group| (group.name().to_string(), group.board_name().to_string()))
        .collect()
}

/// Resolve a leaf name within one board, keeping full paths and member selectors intact.
pub(crate) fn resolve_board_cases<T: BoardTestGroupInfo>(
    groups: &[T],
    board: &str,
    cases: &[String],
) -> anyhow::Result<Vec<String>> {
    cases
        .iter()
        .map(|case| {
            if case.contains('/') {
                return Ok(case.clone());
            }
            let mut matches = groups
                .iter()
                .filter(|group| group.board_name() == board)
                .map(BoardTestGroupInfo::name)
                .filter(|name| name.rsplit('/').next() == Some(case.as_str()));
            let Some(name) = matches.next() else {
                return Ok(case.clone());
            };
            ensure!(
                matches.next().is_none(),
                "ambiguous board case `{case}` on `{board}`; use the full case path"
            );
            Ok(name.to_owned())
        })
        .collect()
}

pub(crate) fn filter_board_test_groups_by_names<T: BoardTestGroupInfo>(
    groups: Vec<T>,
    selected_cases: &[String],
    selected_board: Option<&str>,
    suite_name: &str,
    empty_message: impl FnOnce() -> String,
) -> anyhow::Result<Vec<T>> {
    let selected_boards = selected_board
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    filter_board_test_groups_by_board_names(
        groups,
        selected_cases,
        &selected_boards,
        suite_name,
        empty_message,
    )
}

pub(crate) fn filter_board_test_groups_by_board_names<T: BoardTestGroupInfo>(
    mut groups: Vec<T>,
    selected_cases: &[String],
    selected_boards: &[String],
    suite_name: &str,
    empty_message: impl FnOnce() -> String,
) -> anyhow::Result<Vec<T>> {
    groups.sort_by(|left, right| {
        left.name()
            .cmp(right.name())
            .then_with(|| left.board_name().cmp(right.board_name()))
    });

    if !selected_cases.is_empty() {
        if groups.is_empty() {
            bail!("{}", empty_message());
        }
        let available_names = groups
            .iter()
            .map(BoardTestGroupInfo::name)
            .collect::<std::collections::BTreeSet<_>>();
        let missing = selected_cases
            .iter()
            .filter(|case_name| !available_names.contains(case_name.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        let available = available_names
            .iter()
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        if !missing.is_empty() {
            return Err(anyhow!(
                "unsupported {suite_name} board test case(s) `{}`. Supported cases are: \
                 {available}",
                missing.join(","),
            ));
        }
        groups.retain(|group| {
            selected_cases
                .iter()
                .any(|case_name| group.name() == case_name)
        });
    }

    if !selected_boards.is_empty() {
        if groups.is_empty() {
            bail!("{}", empty_message());
        }
        let available = available_values(groups.iter().map(BoardTestGroupInfo::board_name));
        let missing = selected_boards
            .iter()
            .filter(|board_name| !groups.iter().any(|group| group.board_name() == *board_name))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            let noun = if selected_boards.len() == 1 {
                "board"
            } else {
                "boards"
            };
            return Err(anyhow!(
                "unsupported {suite_name} board test {noun} `{}`. Supported boards are: \
                 {available}",
                missing.join(","),
            ));
        }
        groups.retain(|group| {
            selected_boards
                .iter()
                .any(|board_name| group.board_name() == board_name)
        });
        if groups.is_empty() {
            let noun = if selected_boards.len() == 1 {
                "board"
            } else {
                "boards"
            };
            return Err(anyhow!(
                "unsupported {suite_name} board test {noun} `{}`. Supported boards are: \
                 {available}",
                selected_boards.join(","),
            ));
        }
    }

    if groups.is_empty() {
        bail!("{}", empty_message());
    }

    Ok(groups)
}

pub(crate) fn discover_board_runtime_configs(
    test_group_dir: &Path,
) -> anyhow::Result<Vec<BoardRuntimeConfig>> {
    let mut configs = Vec::new();
    let mut stack = fs::read_dir(test_group_dir)
        .with_context(|| format!("failed to read {}", test_group_dir.display()))?
        .collect::<Result<Vec<_>, _>>()?;

    while let Some(entry) = stack.pop() {
        let path = entry.path();
        if path.is_dir() {
            stack.extend(
                fs::read_dir(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?
                    .collect::<Result<Vec<_>, _>>()?,
            );
            continue;
        }

        if !path.is_file() || path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(board_name) = stem.strip_prefix("board-") else {
            continue;
        };
        let Some(case_dir) = path.parent() else {
            continue;
        };
        configs.push(BoardRuntimeConfig {
            case_dir: case_dir.to_path_buf(),
            board_name: board_name.to_string(),
            config_path: path,
        });
    }

    configs.sort_by(|left, right| {
        left.case_dir
            .cmp(&right.case_dir)
            .then_with(|| left.board_name.cmp(&right.board_name))
    });
    Ok(configs)
}

pub(crate) fn discover_board_case_build_infos(
    test_group_dir: &Path,
    suite_name: &str,
) -> anyhow::Result<Vec<BoardCaseBuildInfo>> {
    discover_board_runtime_configs(test_group_dir)?
        .into_iter()
        .map(|config| config.resolve_build_info(test_group_dir, suite_name))
        .collect()
}

pub(crate) fn load_board_test_required_env(case_dir: &Path) -> anyhow::Result<Vec<String>> {
    Ok(load_board_test_requirements(case_dir)?.required_env)
}

pub(crate) fn board_test_shared_boot(case_dir: &Path, selector: &str) -> anyhow::Result<bool> {
    let requirements = load_board_test_requirements(case_dir)?;
    Ok(requirements.shared_boot
        || requirements
            .shared_boot_selectors
            .iter()
            .any(|selected| selected == selector))
}

fn load_board_test_requirements(case_dir: &Path) -> anyhow::Result<BoardTestRequirements> {
    let path = case_dir.join(BOARD_TEST_REQUIREMENTS_FILE);
    let source = match fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BoardTestRequirements::default());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let requirements: BoardTestRequirements =
        toml::from_str(&source).with_context(|| format!("failed to parse {}", path.display()))?;
    let mut names = BTreeSet::new();
    for name in &requirements.required_env {
        ensure!(
            valid_environment_name(name),
            "invalid required environment variable `{name}` in {}",
            path.display()
        );
        ensure!(
            names.insert(name.as_str()),
            "duplicate required environment variable `{name}` in {}",
            path.display()
        );
    }
    let mut selectors = BTreeSet::new();
    for selector in &requirements.shared_boot_selectors {
        ensure!(
            !selector.is_empty() && selector.trim() == selector && selectors.insert(selector),
            "empty or duplicate shared boot selector in {}",
            path.display()
        );
    }
    Ok(requirements)
}

pub(crate) fn missing_required_env(required: &[String]) -> Vec<String> {
    missing_required_env_with(required, |name| env::var_os(name))
}

fn missing_required_env_with(
    required: &[String],
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Vec<String> {
    required
        .iter()
        .filter(|name| lookup(name).is_none_or(|value| value.is_empty()))
        .cloned()
        .collect()
}

fn valid_environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn available_values<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let available = values
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    if available.is_empty() {
        "<none>".to_string()
    } else {
        available
    }
}

pub(crate) fn finalize_board_test_run(
    suite_name: &str,
    total: usize,
    failed: &[String],
    skipped: &[String],
) -> anyhow::Result<()> {
    if failed.is_empty() {
        if skipped.is_empty() {
            println!("all {suite_name} board test groups passed");
        } else {
            println!(
                "all {suite_name} board test groups completed: {} passed, {} skipped",
                total - skipped.len(),
                skipped.len()
            );
        }
        Ok(())
    } else {
        bail!(
            "{suite_name} board tests failed for {} group(s): {}",
            failed.len(),
            failed.join(", ")
        )
    }
}

pub(crate) struct BoardTestRunState<'a> {
    suite_name: &'a str,
    total: usize,
    failed: Vec<String>,
    skipped: Vec<String>,
}

impl<'a> BoardTestRunState<'a> {
    pub(crate) fn new(suite_name: &'a str, total: usize) -> Self {
        Self {
            suite_name,
            total,
            failed: Vec::new(),
            skipped: Vec::new(),
        }
    }

    pub(crate) fn start_group<T: BoardTestGroupInfo>(&self, index: usize, group: &T) -> String {
        let group_label = format!("{}/{}", group.name(), group.board_name());
        println!(
            "[{}/{}] {} board {}",
            index + 1,
            self.total,
            self.suite_name,
            group_label
        );
        crate::progress::report(&group_label, "running", self.total);
        group_label
    }

    pub(crate) fn pass_group(&self, group_label: &str) {
        crate::progress::report(group_label, "passed", self.total);
        println!("ok: {group_label}");
    }

    pub(crate) fn fail_group(&mut self, group_label: String, err: anyhow::Error) {
        eprintln!("failed: {}: {:#}", group_label, err);
        crate::progress::report(&group_label, "failed", self.total);
        self.failed.push(group_label);
    }

    pub(crate) fn skip_group(&mut self, group_label: String, missing_env: &[String]) {
        println!(
            "skipped: {} (missing or empty required environment: {})",
            group_label,
            missing_env.join(", ")
        );
        crate::progress::report(&group_label, "skipped", self.total);
        self.skipped.push(group_label);
    }

    pub(crate) fn finish(self) -> anyhow::Result<()> {
        finalize_board_test_run(self.suite_name, self.total, &self.failed, &self.skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_board_runtime_configs_recursively() {
        let root = tempfile::tempdir().unwrap();
        let case_dir = root.path().join("normal/case-a");
        fs::create_dir_all(&case_dir).unwrap();
        fs::write(case_dir.join("board-orangepi-5-plus.toml"), "").unwrap();
        fs::write(case_dir.join("qemu-aarch64.toml"), "").unwrap();

        let nested_case_dir = root.path().join("normal/wrapper/case-b");
        fs::create_dir_all(&nested_case_dir).unwrap();
        fs::write(nested_case_dir.join("board-phytiumpi.toml"), "").unwrap();

        let configs = discover_board_runtime_configs(&root.path().join("normal")).unwrap();

        let orangepi = configs
            .iter()
            .find(|config| config.board_name == "orangepi-5-plus")
            .expect("orangepi board config should be discovered");
        let phytiumpi = configs
            .iter()
            .find(|config| config.board_name == "phytiumpi")
            .expect("phytiumpi board config should be discovered");
        assert_eq!(orangepi.case_dir, case_dir);
        assert_eq!(phytiumpi.case_dir, nested_case_dir);
    }

    #[test]
    fn required_environment_treats_absent_and_empty_values_as_missing() {
        let required = vec![
            "ABSENT".to_string(),
            "EMPTY".to_string(),
            "PRESENT".to_string(),
        ];
        let missing = missing_required_env_with(&required, |name| match name {
            "EMPTY" => Some(std::ffi::OsString::new()),
            "PRESENT" => Some(std::ffi::OsString::from("configured")),
            _ => None,
        });

        assert_eq!(missing, ["ABSENT", "EMPTY"]);
    }

    #[test]
    fn shared_boot_opt_in_does_not_enable_other_runtime_variants() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(BOARD_TEST_REQUIREMENTS_FILE);
        assert!(!board_test_shared_boot(root.path(), "fixture-loopback").unwrap());
        fs::write(
            &path,
            "required_env = [\"FIXTURE_ENV\"]\nshared_boot_selectors = [\"fixture-loopback\"]\n",
        )
        .unwrap();
        assert!(board_test_shared_boot(root.path(), "fixture-loopback").unwrap());
        assert!(!board_test_shared_boot(root.path(), "fixture-actuator").unwrap());
        assert_eq!(
            load_board_test_required_env(root.path()).unwrap(),
            ["FIXTURE_ENV"]
        );
        fs::write(&path, "shared_boot = true\n").unwrap();
        assert!(board_test_shared_boot(root.path(), "fixture-loopback").unwrap());
        for invalid in ["[\"fixture\", \"fixture\"]", "[\"\"]", "[\" fixture\"]"] {
            fs::write(&path, format!("shared_boot_selectors = {invalid}\n")).unwrap();
            assert!(board_test_shared_boot(root.path(), "fixture").is_err());
        }
    }

    #[test]
    fn skipped_board_group_does_not_fail_the_run() {
        let mut run = BoardTestRunState::new("starry", 1);

        run.skip_group("wifi/board".to_string(), &["STARRY_WIFI_SSID".to_string()]);

        assert_eq!(run.skipped, ["wifi/board"]);
        assert!(run.finish().is_ok());
    }
}
