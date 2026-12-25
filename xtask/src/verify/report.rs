//! Atomic report persistence and concise terminal summaries.

use std::{io::Write, path::Path};

use anyhow::Context;
use serde_json::Value;

pub fn write_report(path: &Path, report: &Value) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .context("report path has no parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create report directory {}", parent.display()))?;
    let mut bytes = serde_json::to_vec_pretty(report).context("cannot serialize report")?;
    bytes.push(b'\n');
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).context("cannot create temporary report")?;
    temporary
        .write_all(&bytes)
        .context("cannot write temporary report")?;
    temporary
        .as_file()
        .sync_all()
        .context("cannot flush temporary report")?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("cannot publish report {}", path.display()))?;
    Ok(())
}

fn push_findings(report: &Value, lines: &mut Vec<String>) {
    if let Some(findings) = report.get("findings").and_then(Value::as_array) {
        let priority = [
            "counterexample",
            "incomplete",
            "unproved",
            "trust",
            "stale",
            "invalid",
            "missing",
            "tool-missing",
            "blocked",
        ];
        let mut ordered = findings.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|finding| {
            let category = finding
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or("");
            priority
                .iter()
                .position(|candidate| *candidate == category)
                .unwrap_or(priority.len())
        });
        for finding in ordered.into_iter().take(5) {
            let category = finding
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or("invalid");
            let message = finding.get("message").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  [{category}] {message}"));
        }
        if findings.len() > 5 {
            lines.push(format!("  ... {} more findings", findings.len() - 5));
        }
    }
}

pub fn summary(report: &Value, path: &Path) -> String {
    let package = report
        .get("package")
        .and_then(Value::as_str)
        .unwrap_or("<unknown>");
    let ok = report.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mut lines = vec![format!(
        "verify {}: {} ({})",
        package,
        if ok { "PASS" } else { "FAIL" },
        path.display()
    )];
    push_findings(report, &mut lines);
    if let Some(stale) = report.get("stale_source").and_then(Value::as_bool)
        && stale
    {
        lines.push("  source changed while verification was running".to_string());
    }
    lines.join("\n")
}

pub fn run_summary(report: &Value, path: &Path) -> String {
    let ok = report.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mut lines = vec![format!(
        "verify run: {} ({})",
        if ok { "PASS" } else { "FAIL" },
        path.display()
    )];
    push_findings(report, &mut lines);
    if let Some(stale) = report.get("stale_source").and_then(Value::as_bool)
        && stale
    {
        lines.push("  source changed during verification run".to_string());
    }
    lines.join("\n")
}
