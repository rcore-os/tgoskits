//! Local Verus verification entry point (`cargo xtask verify`).

mod environment;
mod evaluation;
mod manifest;
mod report;
mod report_parse;
mod runner;
mod selection;
mod source_audit;

use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};
use clap::Parser;
use environment::SourceSnapshot;
use evaluation::Finding;
use manifest::Workspace;
use selection::PlanItem;
use serde_json::{Value, json};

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
    run_source: Option<&SourceSnapshot>,
) -> anyhow::Result<(PathBuf, Value)> {
    let package_dir = run_dir.join(&item.package.name);
    std::fs::create_dir_all(&package_dir).with_context(|| {
        format!(
            "cannot create package report directory {}",
            package_dir.display()
        )
    })?;
    let source = environment::source_snapshot(&workspace.root).ok();
    let stale_source = run_source.is_none() || source.as_ref() != run_source;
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
        "run_source": run_source,
        "source": source.clone(),
        "source_after": source,
        "stale_source": stale_source,
        "environment": {},
        "observed": {"executed": false, "reason": "blocked"},
    });
    let path = package_dir.join("report.json");
    report::write_report(&path, &report)?;
    Ok((path, report))
}

fn package_summary_entry(
    item: &PlanItem,
    report_path: &Path,
    ok: bool,
    blocked: bool,
    stale_source: bool,
) -> Value {
    json!({
        "package": item.package.name,
        "version": item.package.version,
        "is_root": item.is_root,
        "dependencies": item.dependencies,
        "ok": ok,
        "blocked": blocked,
        "stale_source": stale_source,
        "report_path": report_path,
    })
}

pub fn run(root: &Path, args: &[OsString]) -> anyhow::Result<()> {
    let cli = VerifyCli::parse_from(
        std::iter::once(OsString::from("cargo xtask verify")).chain(args.iter().cloned()),
    );
    let initial_source = environment::source_snapshot(root);
    let workspace = Workspace::load(root)?;
    let plan = workspace.select(&cli.packages, cli.all, cli.since.as_deref())?;
    let post_plan_source = environment::source_snapshot(&workspace.root);
    if plan.is_empty() {
        let run_source = initial_source
            .map_err(|error| anyhow::anyhow!("cannot capture run source snapshot: {error:#}"))?;
        let after_plan = post_plan_source.map_err(|error| {
            anyhow::anyhow!("cannot confirm run source snapshot after selection: {error:#}")
        })?;
        if after_plan != run_source {
            bail!("source changed while loading workspace metadata and verification plan");
        }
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

    let run_source = initial_source.as_ref().ok();
    let pre_run_failure: Option<(Finding, &'static str, Option<&SourceSnapshot>)> =
        match (&initial_source, &post_plan_source) {
            (Err(error), _) => Some((
                Finding::new(
                    "incomplete",
                    format!("cannot capture run source snapshot: {error:#}"),
                ),
                "source-snapshot-failed",
                None,
            )),
            (Ok(_), Err(error)) => Some((
                Finding::new(
                    "incomplete",
                    format!("cannot confirm run source snapshot after selection: {error:#}"),
                ),
                "source-snapshot-failed",
                None,
            )),
            (Ok(before), Ok(after)) if before != after => Some((
                Finding::new(
                    "stale",
                    "source changed while loading workspace metadata and verification plan",
                ),
                "stale-source",
                Some(after),
            )),
            (Ok(_), Ok(_)) => None,
        };

    let mut failed = BTreeSet::new();
    let mut blocked = BTreeSet::new();
    let mut package_summaries = Vec::with_capacity(plan.len());
    let mut any_package_stale = pre_run_failure.is_some();

    for item in &plan {
        let report_path = run_dir.join(&item.package.name).join("report.json");
        let failed_dependencies = item
            .dependencies
            .iter()
            .filter(|dependency| failed.contains(*dependency) || blocked.contains(*dependency))
            .cloned()
            .collect::<Vec<_>>();
        if !failed_dependencies.is_empty() {
            let mut pkg_stale = any_package_stale;
            match write_blocked_report(&workspace, item, &run_dir, &failed_dependencies, run_source)
            {
                Ok((path, report)) => {
                    pkg_stale = report
                        .get("stale_source")
                        .and_then(Value::as_bool)
                        .unwrap_or(pkg_stale);
                    println!("{}", report::summary(&report, &path));
                }
                Err(error) => {
                    eprintln!(
                        "verify {}: BLOCKED report write failed: {error:#}",
                        item.package.name
                    );
                }
            }
            any_package_stale |= pkg_stale;
            blocked.insert(item.package.name.clone());
            package_summaries.push(package_summary_entry(
                item,
                &report_path,
                false,
                true,
                pkg_stale,
            ));
            continue;
        }
        if let Some((finding, reason, observed_source)) = &pre_run_failure {
            match runner::write_source_failure_report(
                &item.package,
                &run_dir,
                run_source,
                *observed_source,
                finding.clone(),
                reason,
                0.0,
            ) {
                Ok(report) => {
                    println!("{}", report::summary(&report, &report_path));
                }
                Err(error) => {
                    eprintln!("verify {}: ERROR: {error:#}", item.package.name);
                }
            }
            failed.insert(item.package.name.clone());
            package_summaries.push(package_summary_entry(
                item,
                &report_path,
                false,
                false,
                true,
            ));
            continue;
        }
        let active_run_source =
            run_source.expect("run_source captured when pre_run_failure is None");
        match runner::run_package(&workspace, &item.package, &run_dir, active_run_source) {
            Ok(report) => {
                println!("{}", report::summary(&report, &report_path));
                let ok = report.get("ok").and_then(Value::as_bool) == Some(true);
                let stale = report
                    .get("stale_source")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                any_package_stale |= stale;
                if !ok {
                    failed.insert(item.package.name.clone());
                }
                package_summaries.push(package_summary_entry(item, &report_path, ok, false, stale));
            }
            Err(error) => {
                eprintln!("verify {}: ERROR: {error:#}", item.package.name);
                failed.insert(item.package.name.clone());
                package_summaries.push(package_summary_entry(
                    item,
                    &report_path,
                    false,
                    false,
                    false,
                ));
            }
        }
    }

    let final_source = environment::source_snapshot(&workspace.root);
    let mut run_findings = Vec::new();
    if let Some((finding, ..)) = &pre_run_failure {
        run_findings.push(finding.clone());
    }
    let mut run_stale = any_package_stale;
    match (&initial_source, &final_source) {
        (Ok(expected), Ok(after)) if expected != after => {
            run_stale = true;
            run_findings.push(Finding::new(
                "stale",
                "source changed before verification run completed",
            ));
        }
        (Ok(_), Err(error)) => {
            run_stale = true;
            run_findings.push(Finding::new(
                "incomplete",
                format!("cannot capture source snapshot after verification run: {error:#}"),
            ));
        }
        _ => {}
    }
    if run_stale
        && !run_findings
            .iter()
            .any(|finding| finding.category == "stale" || finding.category == "incomplete")
    {
        run_findings.push(Finding::new(
            "stale",
            "source changed during verification run",
        ));
    }
    run_findings.sort();
    run_findings.dedup();

    let run_ok = failed.is_empty() && blocked.is_empty() && run_findings.is_empty() && !run_stale;
    let run_report = json!({
        "tool": "verus",
        "ok": run_ok,
        "run_source": run_source,
        "source_after": final_source.as_ref().ok(),
        "stale_source": run_stale,
        "findings": run_findings,
        "failed_packages": failed,
        "blocked_packages": blocked,
        "packages": package_summaries,
    });
    let run_report_path = run_dir.join("report.json");
    report::write_report(&run_report_path, &run_report)?;
    println!("{}", report::run_summary(&run_report, &run_report_path));

    if !run_ok {
        if !failed.is_empty() || !blocked.is_empty() {
            let mut names = failed.union(&blocked).cloned().collect::<Vec<_>>();
            names.sort();
            bail!("verification failed for {}", names.join(", "));
        }
        let detail = run_findings
            .first()
            .map(|finding| finding.message.as_str())
            .unwrap_or("source snapshot mismatch");
        bail!("verification run failed: {detail}");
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
