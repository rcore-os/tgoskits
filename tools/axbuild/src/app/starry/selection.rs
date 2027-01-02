use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, ensure};

use super::{
    ArgsAppBoard, ArgsAppQemu, StarryAppKind,
    discovery::{
        bind_legacy_override, case_directory, discover, parse_qemu_run, resolve_case_relative_path,
        validate_case_name,
    },
    preparation::HOST_PREBUILD,
};
use crate::{app::catalog::AppEntry, context::DEFAULT_STARRY_ARCH};

pub(crate) fn print_apps(workspace: &Path, kind: Option<StarryAppKind>) -> anyhow::Result<()> {
    let entries = discover(workspace, true)?;
    let ignored_benchmarks = read_legacy_benchmark_ignore(workspace)?;
    let mut apps = BTreeMap::<_, (bool, bool, bool)>::new();
    for entry in &entries {
        if ignored_benchmarks.contains(entry.id.as_str()) {
            continue;
        }
        let (qemu, board, prebuild) = apps.entry(&entry.id).or_default();
        *qemu |= entry.env == "qemu";
        *board |= entry.env == "board";
        *prebuild |= entry.prepare.iter().any(|step| step.kind == HOST_PREBUILD);
    }
    for (id, (qemu, board, prebuild)) in apps {
        let (value, label) = match (qemu, board) {
            (true, true) => (StarryAppKind::Both, "qemu+board"),
            (true, false) => (StarryAppKind::Qemu, "qemu"),
            _ => (StarryAppKind::Board, "board"),
        };
        if kind.is_some_and(|kind| value != kind && value != StarryAppKind::Both) {
            continue;
        }
        let prebuild = if prebuild { " prebuild" } else { "" };
        println!("{label}\t{id}{prebuild}");
    }
    Ok(())
}

pub(super) fn select_qemu(workspace: &Path, args: &ArgsAppQemu) -> anyhow::Result<Vec<AppEntry>> {
    ensure!(
        args.all ^ args.test_case.is_some(),
        "`starry app qemu` requires exactly one of --all or -t/--test-case"
    );
    let entries = discover(
        workspace,
        args.test_case
            .as_deref()
            .is_some_and(|id| id.starts_with("benchmark/")),
    )?;
    let arch = args.arch.as_deref().unwrap_or(DEFAULT_STARRY_ARCH);
    if args.all {
        ensure!(
            args.qemu_config.is_none(),
            "--qemu-config requires an explicit app"
        );
        return Ok(entries
            .into_iter()
            .filter(|entry| {
                entry.env == "qemu"
                    && entry.target == arch
                    && entry.automatic
                    && entry.variant.is_none()
            })
            .collect());
    }

    let id = validate_case_name(
        args.test_case
            .as_deref()
            .context("missing Starry app selection")?,
    )?;
    let mut entries = entries
        .into_iter()
        .filter(|entry| entry.env == "qemu" && entry.id == id)
        .collect::<Vec<_>>();
    ensure!(!entries.is_empty(), "unknown Starry QEMU app `{id}`");
    if let Some(path) = &args.qemu_config {
        let directory = case_directory(workspace, id);
        let run = std::path::absolute(resolve_case_relative_path(&directory, path))?;
        let arch = match &args.arch {
            Some(arch) => arch,
            None => run
                .file_name()
                .and_then(|name| name.to_str())
                .map(parse_qemu_run)
                .transpose()?
                .flatten()
                .map_or(arch, |(arch, _)| arch),
        };
        if let Some(index) = entries
            .iter()
            .position(|entry| entry.target == arch && entry.run == run)
        {
            return Ok(vec![entries.swap_remove(index)]);
        }
        return Ok(vec![bind_legacy_override(
            workspace,
            &entries[0],
            arch,
            run.clone(),
        )?]);
    }
    // Single-ended benchmark diagnostics traditionally use qemu-<arch>-benchmark.toml.
    // Never infer a named variant for an ordinary application.
    let diagnostic = id.starts_with("benchmark/").then_some("benchmark");
    let matching = entries
        .iter()
        .position(|entry| entry.target == arch && entry.variant.as_deref() == diagnostic)
        .or_else(|| {
            entries
                .iter()
                .position(|entry| entry.target == arch && entry.variant.is_none())
        });
    let available = || {
        entries
            .iter()
            .map(|entry| entry.run.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let index = matching.with_context(|| {
        format!(
            "Starry app `{id}` does not provide `qemu-{arch}.toml`; pass --qemu-config to select \
             one of: {}",
            available()
        )
    })?;
    Ok(vec![entries.swap_remove(index)])
}

pub(super) fn select_board(workspace: &Path, args: &ArgsAppBoard) -> anyhow::Result<AppEntry> {
    let id = validate_case_name(&args.test_case)?;
    let mut entries = discover(workspace, id.starts_with("benchmark/"))?
        .into_iter()
        .filter(|entry| entry.env == "board")
        .collect::<Vec<_>>();
    let available = entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    entries.retain(|entry| entry.id == id);
    ensure!(
        !entries.is_empty(),
        "unknown Starry app case `{id}`; available board cases: {available}"
    );
    if let Some(path) = &args.board_config {
        let directory = case_directory(workspace, id);
        let run = std::path::absolute(resolve_case_relative_path(&directory, path))?;
        if let Some(index) = entries.iter().position(|entry| entry.run == run) {
            return Ok(entries.swap_remove(index));
        }
        let template = &entries[0];
        return bind_legacy_override(workspace, template, &template.target, run);
    }
    ensure!(
        entries.len() == 1,
        "Starry app `{id}` provides multiple board configs; pass --board-config"
    );
    Ok(entries.remove(0))
}

pub(super) fn missing_caps(entry: &AppEntry, caps: &[String]) -> Vec<String> {
    entry
        .requires
        .iter()
        .filter(|required| !caps.contains(required))
        .cloned()
        .collect()
}

pub(super) fn require_caps(entry: &AppEntry, caps: &[String]) -> anyhow::Result<()> {
    let missing = missing_caps(entry, caps);
    ensure!(
        missing.is_empty(),
        "Starry app `{}` is missing required capabilities: {}",
        entry.id,
        missing.join(", ")
    );
    Ok(())
}

fn read_legacy_benchmark_ignore(workspace: &Path) -> anyhow::Result<BTreeSet<String>> {
    let path = workspace.join("tests/benchmarks/.ignore");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    Ok(content
        .lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix("tests/benchmarks/starry/"))
        .map(|id| format!("benchmark/{id}"))
        .collect())
}

#[cfg(test)]
#[path = "tests/selection.rs"]
mod tests;
