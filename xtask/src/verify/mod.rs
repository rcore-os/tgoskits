//! Local Verus verification entry point (`cargo xtask verify`).

mod environment;
mod evidence;
mod manifest;
mod report;
mod runner;

use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};
use clap::Parser;
use manifest::{PlanItem, Workspace};
use serde_json::json;

#[derive(Debug, Parser)]
#[command(
    name = "cargo xtask verify",
    about = "Run reviewed local Verus verification for workspace packages"
)]
struct VerifyCli {
    /// Registered verification package; may be repeated.
    #[arg(short = 'p', long = "package", value_name = "PACKAGE")]
    packages: Vec<String>,

    /// Verify every registered workspace package.
    #[arg(long, conflicts_with_all = ["packages", "since"])]
    all: bool,

    /// Verify registered packages affected by changes since a git reference.
    #[arg(long, value_name = "REF", conflicts_with_all = ["packages", "all"])]
    since: Option<String>,
}

fn pending_run_dir(root: &Path) -> anyhow::Result<PathBuf> {
    let parent = root.join("target/formal-verification/verus");
    std::fs::create_dir_all(&parent).with_context(|| {
        format!(
            "cannot create verification report root {}",
            parent.display()
        )
    })?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base = format!("run-{}-{nonce:x}", process::id());
    for attempt in 0..100u32 {
        let name = if attempt == 0 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let candidate = parent.join(name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "cannot create verification run directory {}",
                        candidate.display()
                    )
                });
            }
        }
    }
    bail!("cannot allocate a unique verification run directory")
}

fn write_blocked_report(
    workspace: &Workspace,
    item: &PlanItem,
    run_dir: &Path,
    blocked_by: &[String],
) -> anyhow::Result<PathBuf> {
    let package_dir = run_dir.join(&item.package.name);
    std::fs::create_dir_all(&package_dir).with_context(|| {
        format!(
            "cannot create package report directory {}",
            package_dir.display()
        )
    })?;
    let source = environment::source_snapshot(&workspace.root).ok();
    let properties = item
        .package
        .properties
        .iter()
        .map(|property| {
            json!({
                "id": property.id,
                "note": property.note,
                "status": "blocked",
                "production": [],
                "proofs": [],
                "witnesses": [],
                "missing": [],
                "obligations": {},
                "failed_proof_notes": {},
            })
        })
        .collect::<Vec<_>>();
    let report = json!({
        "tool": "verus",
        "package": item.package.name,
        "version": item.package.version,
        "ok": false,
        "blocked": true,
        "blocked_by": blocked_by,
        "findings": [{
            "category": "blocked",
            "message": format!("verification blocked by failed required dependency: {}", blocked_by.join(", ")),
        }],
        "properties": properties,
        "source": source.clone(),
        "source_after": source,
        "stale_source": false,
        "environment": {},
        "observed": {"executed": false, "reason": "blocked"},
    });
    let path = package_dir.join("report.json");
    report::write_report(&path, &report)?;
    Ok(path)
}

pub fn run(root: &Path, args: &[OsString]) -> anyhow::Result<()> {
    let cli = VerifyCli::parse_from(
        std::iter::once(OsString::from("cargo xtask verify")).chain(args.iter().cloned()),
    );
    let workspace = Workspace::load(root)?;
    let plan = workspace.select(&cli.packages, cli.all, cli.since.as_deref())?;
    if plan.is_empty() {
        return Ok(());
    }
    for item in &plan {
        let role = if item.is_root {
            "selected"
        } else {
            "required dependency"
        };
        println!("verify package {} ({role})", item.package.name);
    }
    let run_dir = pending_run_dir(&workspace.root)?;
    println!("verification report directory: {}", run_dir.display());

    let mut failed = BTreeSet::new();
    let mut blocked = BTreeSet::new();
    for item in &plan {
        let failed_dependencies = item
            .dependencies
            .iter()
            .filter(|dependency| failed.contains(*dependency) || blocked.contains(*dependency))
            .cloned()
            .collect::<Vec<_>>();
        if !failed_dependencies.is_empty() {
            match write_blocked_report(&workspace, item, &run_dir, &failed_dependencies) {
                Ok(report_path) => {
                    let report = std::fs::read_to_string(&report_path)
                        .ok()
                        .and_then(|text| serde_json::from_str(&text).ok())
                        .unwrap_or_else(|| json!({"package": item.package.name, "ok": false}));
                    println!("{}", report::summary(&report, &report_path));
                }
                Err(error) => {
                    eprintln!(
                        "verify {}: BLOCKED report write failed: {error:#}",
                        item.package.name
                    );
                }
            }
            blocked.insert(item.package.name.clone());
            continue;
        }
        match runner::run_package(&workspace, &item.package, &run_dir) {
            Ok(report) => {
                let report_path = run_dir.join(&item.package.name).join("report.json");
                println!("{}", report::summary(&report, &report_path));
                if report.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                    failed.insert(item.package.name.clone());
                }
            }
            Err(error) => {
                eprintln!("verify {}: ERROR: {error:#}", item.package.name);
                failed.insert(item.package.name.clone());
            }
        }
    }
    if !failed.is_empty() || !blocked.is_empty() {
        let mut names = failed.union(&blocked).cloned().collect::<Vec<_>>();
        names.sort();
        bail!("verification failed for {}", names.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_rejects_conflicting_selectors() {
        let error = VerifyCli::try_parse_from(["verify", "--package", "ax-memory-set", "--all"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
