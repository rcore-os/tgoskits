use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, ensure};
use serde::Deserialize;

use super::{
    build_config::{discover_optional_build_config, resolve_board_build_config},
    preparation::{HOST_PREBUILD, plan_preparation},
};
use crate::{app::catalog::AppEntry, context::starry_target_for_arch_checked};

pub(crate) const BENCHMARK_APP_PREFIX: &str = "benchmark";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    automatic: Option<bool>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    variants: BTreeMap<String, ManifestVariant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestVariant {
    arch: String,
    run: String,
}

#[derive(Clone, Default)]
struct Policy {
    automatic: Option<bool>,
    requires: BTreeSet<String>,
    inputs: BTreeSet<PathBuf>,
}

struct Tree<'a> {
    workspace: &'a Path,
    root: PathBuf,
    benchmark: bool,
}

pub(crate) fn catalog(root: &Path) -> anyhow::Result<Vec<AppEntry>> {
    discover(root, false)
}

pub(super) fn discover(root: &Path, include_benchmarks: bool) -> anyhow::Result<Vec<AppEntry>> {
    let workspace = root
        .canonicalize()
        .with_context(|| format!("cannot resolve Starry workspace {}", root.display()))?;
    ensure!(
        workspace.join("apps/starry").is_dir()
            || (include_benchmarks && workspace.join("tests/benchmarks/starry").is_dir()),
        "missing Starry apps directory `{}`",
        workspace.join("apps/starry").display()
    );
    let mut entries = Vec::new();
    for (relative, benchmark) in [("apps/starry", false), ("tests/benchmarks/starry", true)] {
        if benchmark && !include_benchmarks {
            continue;
        }
        let root = workspace.join(relative);
        if !root.exists() && !root.is_symlink() {
            continue;
        }
        ensure!(
            root.is_dir(),
            "missing Starry apps directory `{}`",
            root.display()
        );
        check_source(&workspace, &root)?;
        Tree {
            workspace: &workspace,
            root: root.clone(),
            benchmark,
        }
        .collect(&root, &Policy::default(), &mut entries)?;
    }
    entries.sort_by(|a, b| entry_key(a).cmp(&entry_key(b)));
    for pair in entries.windows(2) {
        ensure!(
            entry_key(&pair[0]) != entry_key(&pair[1]),
            "duplicate Starry app selection {:?}: {} and {}",
            entry_key(&pair[0]),
            pair[0].run.display(),
            pair[1].run.display()
        );
    }
    Ok(entries)
}

fn entry_key(entry: &AppEntry) -> (&str, &str, &str, Option<&str>) {
    (
        &entry.id,
        &entry.env,
        &entry.target,
        entry.variant.as_deref(),
    )
}

impl Tree<'_> {
    fn collect(
        &self,
        dir: &Path,
        inherited: &Policy,
        entries: &mut Vec<AppEntry>,
    ) -> anyhow::Result<()> {
        let (policy, declared_variants) = read_policy(self.workspace, dir, inherited)?;
        let id = self.id(dir)?;
        let mut children = Vec::new();
        for file in
            fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let file = file?;
            let name = file.file_name();
            let name = name.to_str().context("non-UTF-8 Starry app path")?;
            let path = file.path();
            if file.file_type()?.is_dir() {
                if !is_input_directory(name) && !(has_grouped_variants(&id) && name == "qemu") {
                    children.push(path);
                }
            } else if let Some((arch, variant)) = parse_qemu_run(name)? {
                self.add_run(
                    RunSelection {
                        workspace: self.workspace,
                        directory: dir,
                        id: &id,
                        env: "qemu",
                        target: arch,
                        variant: variant.map(str::to_owned),
                        run: path,
                    },
                    &policy,
                    entries,
                )?;
            } else if let Some(board) = parse_board_run(name)? {
                self.add_run(
                    RunSelection {
                        workspace: self.workspace,
                        directory: dir,
                        id: &id,
                        env: "board",
                        target: board,
                        variant: None,
                        run: path,
                    },
                    &policy,
                    entries,
                )?;
            }
        }
        for (variant, config) in declared_variants {
            validate_segment(&variant)?;
            let run = dir.join(validate_relative(&config.run)?);
            self.add_run(
                RunSelection {
                    workspace: self.workspace,
                    directory: dir,
                    id: &id,
                    env: "qemu",
                    target: &config.arch,
                    variant: Some(variant),
                    run,
                },
                &policy,
                entries,
            )?;
        }
        if has_grouped_variants(&id) && dir.join("qemu").is_dir() {
            self.collect_grouped_variants(dir, &id, &policy, entries)?;
        }
        for child in children {
            self.collect(&child, &policy, entries)?;
        }
        Ok(())
    }

    fn id(&self, dir: &Path) -> anyhow::Result<String> {
        let relative = dir.strip_prefix(&self.root)?;
        let path = relative.to_str().context("non-UTF-8 Starry app ID")?;
        if self.benchmark && !path.is_empty() {
            Ok(format!("{BENCHMARK_APP_PREFIX}/{path}"))
        } else {
            ensure!(
                self.benchmark || path.split('/').next() != Some(BENCHMARK_APP_PREFIX),
                "Starry app directory `{BENCHMARK_APP_PREFIX}` is reserved"
            );
            Ok(path.to_owned())
        }
    }

    fn add_run(
        &self,
        run: RunSelection<'_>,
        policy: &Policy,
        entries: &mut Vec<AppEntry>,
    ) -> anyhow::Result<()> {
        ensure!(
            !run.id.is_empty(),
            "runtime config requires an app directory: {}",
            run.run.display()
        );
        let automatic = !self.benchmark
            && run.env == "qemu"
            && run.variant.is_none()
            && policy.automatic.unwrap_or(true);
        entries.push(bind_entry(run, automatic, policy, false)?);
        Ok(())
    }

    fn collect_grouped_variants(
        &self,
        dir: &Path,
        id: &str,
        inherited: &Policy,
        entries: &mut Vec<AppEntry>,
    ) -> anyhow::Result<()> {
        let qemu_dir = dir.join("qemu");
        check_source(self.workspace, &qemu_dir)?;
        let (policy, declarations) = read_policy(self.workspace, &qemu_dir, inherited)?;
        ensure!(declarations.is_empty(), "declare variants in {id}/app.toml");
        for group in ["all", "debug", "phase"] {
            let child = qemu_dir.join(group);
            if !child.is_dir() {
                continue;
            }
            check_source(self.workspace, &child)?;
            let (policy, declarations) = read_policy(self.workspace, &child, &policy)?;
            ensure!(declarations.is_empty(), "declare variants in {id}/app.toml");
            for file in fs::read_dir(&child)? {
                let file = file?;
                let name = file.file_name();
                let name = name.to_str().context("non-UTF-8 Starry variant path")?;
                if let Some((arch, suffix)) = parse_qemu_run(name)? {
                    let variant = suffix
                        .map_or_else(|| group.to_owned(), |suffix| format!("{group}/{suffix}"));
                    self.add_run(
                        RunSelection {
                            workspace: self.workspace,
                            directory: dir,
                            id,
                            env: "qemu",
                            target: arch,
                            variant: Some(variant),
                            run: file.path(),
                        },
                        &policy,
                        entries,
                    )?;
                }
            }
        }
        Ok(())
    }
}

pub(super) struct RunSelection<'a> {
    pub workspace: &'a Path,
    pub directory: &'a Path,
    pub id: &'a str,
    pub env: &'a str,
    pub target: &'a str,
    pub run: PathBuf,
    pub variant: Option<String>,
}

fn bind_entry(
    selection: RunSelection<'_>,
    automatic: bool,
    policy: &Policy,
    external_run: bool,
) -> anyhow::Result<AppEntry> {
    let RunSelection {
        workspace,
        directory,
        id,
        env,
        target,
        run,
        variant,
    } = selection;
    if !external_run {
        check_source(workspace, &run)?;
    }
    ensure!(
        run.is_file(),
        "missing Starry run configuration {}",
        run.display()
    );
    let build = if env == "qemu" {
        let config_owner = run
            .parent()
            .filter(|parent| parent.starts_with(directory))
            .unwrap_or(directory);
        discover_optional_build_config(
            workspace,
            config_owner,
            starry_target_for_arch_checked(target)?,
        )?
    } else {
        Some(resolve_board_build_config(workspace, directory, &run)?.0)
    };
    let build = build.and_then(|input| input.source.path().map(Path::to_path_buf));
    if let Some(path) = &build {
        check_source(workspace, path)?;
    }
    let mut inputs = policy.inputs.clone();
    let prepare = plan_preparation(workspace, directory, id, env, target, &run, &mut inputs)?;
    Ok(AppEntry {
        id: id.to_owned(),
        env: env.to_owned(),
        target: target.to_owned(),
        variant,
        automatic,
        requires: policy.requires.iter().cloned().collect(),
        build,
        run,
        inputs: inputs.into_iter().collect(),
        prepare,
    })
}

// Only the one-release legacy entry accepts an explicit external run config.
pub(super) fn bind_legacy_override(
    root: &Path,
    template: &AppEntry,
    target: &str,
    run: PathBuf,
) -> anyhow::Result<AppEntry> {
    let root = root.canonicalize()?;
    let directory = case_directory(&root, &template.id);
    let app_root = if template.id.starts_with("benchmark/") {
        root.join("tests/benchmarks/starry")
    } else {
        root.join("apps/starry")
    };
    let ancestors = directory
        .ancestors()
        .take_while(|dir| dir.starts_with(&app_root))
        .collect::<Vec<_>>();
    let mut policy = Policy::default();
    for dir in ancestors.into_iter().rev() {
        (policy, _) = read_policy(&root, dir, &policy)?;
    }
    bind_entry(
        RunSelection {
            workspace: &root,
            directory: &directory,
            id: &template.id,
            env: &template.env,
            target,
            run,
            variant: None,
        },
        false,
        &policy,
        true,
    )
}

fn read_policy(
    workspace: &Path,
    dir: &Path,
    inherited: &Policy,
) -> anyhow::Result<(Policy, BTreeMap<String, ManifestVariant>)> {
    let path = dir.join("app.toml");
    let mut policy = inherited.clone();
    if !path.exists() && !path.is_symlink() {
        return Ok((policy, BTreeMap::new()));
    }
    check_source(workspace, &path)?;
    let manifest: Manifest = toml::from_str(&fs::read_to_string(&path)?)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    policy.automatic = manifest.automatic.or(policy.automatic);
    for requirement in manifest.requires {
        ensure!(
            !requirement.is_empty() && requirement.trim() == requirement,
            "invalid capability in {}: {requirement:?}",
            path.display()
        );
        policy.requires.insert(requirement);
    }
    policy.inputs.insert(path);
    for input in manifest.inputs {
        // Shared inputs may be relative to the declaring manifest, but may not
        // escape the workspace, including through symlinks.
        let relative = Path::new(&input);
        ensure!(
            !input.is_empty() && !relative.is_absolute(),
            "invalid app input {input:?}"
        );
        let canonical = check_source(workspace, &dir.join(relative))?;
        policy.inputs.insert(canonical);
    }
    Ok((policy, manifest.variants))
}

fn is_input_directory(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "c" | "rust" | "sh" | "python" | "runner" | "target" | "configs"
        )
}

fn has_grouped_variants(id: &str) -> bool {
    matches!(id, "apache" | "nginx")
}

pub(super) fn parse_qemu_run(name: &str) -> anyhow::Result<Option<(&str, Option<&str>)>> {
    let Some(run) = name
        .strip_prefix("qemu-")
        .and_then(|name| name.strip_suffix(".toml"))
    else {
        return Ok(None);
    };
    let (arch, variant) = run
        .split_once('-')
        .map_or((run, None), |(arch, variant)| (arch, Some(variant)));
    starry_target_for_arch_checked(arch)
        .with_context(|| format!("invalid Starry QEMU configuration name `{name}`"))?;
    if let Some(variant) = variant {
        validate_segment(variant)?;
    }
    Ok(Some((arch, variant)))
}

fn parse_board_run(name: &str) -> anyhow::Result<Option<&str>> {
    let Some(board) = name
        .strip_prefix("board-")
        .and_then(|name| name.strip_suffix(".toml"))
    else {
        return Ok(None);
    };
    validate_segment(board)?;
    Ok(Some(board))
}

fn validate_segment(value: &str) -> anyhow::Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid Starry app selector `{value}`"
    );
    Ok(())
}

pub(super) fn validate_case_name(case_name: &str) -> anyhow::Result<&str> {
    validate_relative(case_name.trim())
}

fn validate_relative(value: &str) -> anyhow::Result<&str> {
    ensure!(
        !value.is_empty()
            && !value.contains('\\')
            && value
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
            && Path::new(value)
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "invalid Starry relative path `{value}`"
    );
    Ok(value)
}

pub(super) fn check_source(workspace: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("missing Starry input {}", path.display()))?;
    ensure!(
        canonical.starts_with(workspace),
        "Starry input escapes workspace: {}",
        path.display()
    );
    Ok(canonical)
}

pub(super) fn case_directory(workspace: &Path, id: &str) -> PathBuf {
    if let Some(relative) = id.strip_prefix("benchmark/") {
        workspace.join("tests/benchmarks/starry").join(relative)
    } else {
        workspace.join("apps/starry").join(id)
    }
}

pub(super) fn resolve_case_relative_path(case_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let local = case_dir.join(path);
    if local.exists() {
        local
    } else {
        path.to_path_buf()
    }
}

pub(super) fn owner_prepare_source<'a>(entry: &'a AppEntry, kind: &str) -> Option<&'a Path> {
    entry
        .prepare
        .iter()
        .find(|step| step.kind == kind)
        .and_then(|step| step.source.as_deref())
}

pub(super) fn to_case(root: &Path, entry: &AppEntry) -> super::StarryAppCase {
    use super::StarryAppCase;
    StarryAppCase {
        name: entry.id.clone(),
        case_dir: case_directory(root, &entry.id),
        prebuild_path: owner_prepare_source(entry, HOST_PREBUILD).map(Path::to_path_buf),
    }
}

#[cfg(test)]
#[path = "tests/discovery.rs"]
mod tests;
