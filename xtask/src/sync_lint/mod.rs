use std::{collections::HashSet, path::PathBuf};

use anyhow::{Context, bail};
use clap::Args;

mod git;
mod parser;
mod rules;

#[cfg(test)]
mod tests;

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyncLintArgs {
    /// Run sync-lint only for Rust files changed since the git ref
    #[arg(long, value_name = "REF")]
    pub(crate) since: Option<String>,
}

pub(crate) fn run_sync_lint_command(args: &SyncLintArgs) -> anyhow::Result<()> {
    let workspace_root = axbuild::context::workspace_root_path()?;
    let workspace_manifest = workspace_root.join("Cargo.toml");
    let metadata = cargo_metadata::MetadataCommand::new()
        .current_dir(&workspace_root)
        .no_deps()
        .manifest_path(&workspace_manifest)
        .exec()
        .context("failed to load cargo metadata")?;
    let workspace_root = metadata.workspace_root.clone().into_std_path_buf();
    let packages = git::workspace_packages(&metadata);
    let selection = git::select_sync_lint_files(&workspace_root, &packages, args.since.as_deref())?;

    match &selection {
        git::SyncLintSelection::All { reason } => {
            if let Some(reason) = reason {
                println!("sync-lint fell back to full workspace scan: {reason}");
            }
            println!(
                "running sync-lint for {} workspace package(s) from {}",
                packages.len(),
                workspace_root.display()
            );
        }
        git::SyncLintSelection::Files(files) => {
            println!(
                "running incremental sync-lint for {} changed Rust file(s) from {}",
                files.len(),
                workspace_root.display()
            );
        }
    }

    let files = match selection {
        git::SyncLintSelection::All { .. } => git::workspace_rust_source_files(&packages)?,
        git::SyncLintSelection::Files(files) => files,
    };
    let findings = parser::files_findings(files)?;

    if findings.is_empty() {
        println!("all sync-lint checks passed");
        return Ok(());
    }

    println!(
        "sync-lint found {} issue(s) across {} file(s):",
        findings.len(),
        findings
            .iter()
            .map(|finding| finding.path.clone())
            .collect::<HashSet<PathBuf>>()
            .len()
    );
    for finding in &findings {
        println!(
            "{}:{}:{}: {} [{}]",
            finding.path.display(),
            finding.line,
            finding.column,
            finding.message,
            finding.rule.label()
        );
    }

    bail!("sync-lint found {} issue(s)", findings.len())
}
