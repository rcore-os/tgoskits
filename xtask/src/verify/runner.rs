//! Runs one package's Verus verification and writes its report.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use super::{
    environment::{self, SourceSnapshot, ToolEnvironment},
    evaluation::{self, Finding, PropertyReport},
    manifest::{CRATES_IO, TARGET, VERUS_TOOLCHAIN, VSTD_VERSION, VerifiedPackage, Workspace},
    report, report_parse, source_audit,
};

struct CargoObservation {
    features: Vec<String>,
    vstd_version: String,
    vstd_source: String,
    vstd_features: Vec<String>,
}

struct Execution {
    exit_status: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
}

fn command_with_env(program: &str, args: &[String], envs: &[(&str, &str)]) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command
}

fn cargo_vstd_source(root: &Path, package: &VerifiedPackage) -> anyhow::Result<String> {
    let feature = format!("{}/verus", package.name);
    let output = command_with_env(
        "cargo",
        &[
            "metadata".to_string(),
            "--locked".to_string(),
            "--format-version=1".to_string(),
            "--filter-platform".to_string(),
            TARGET.to_string(),
            "--features".to_string(),
            feature,
        ],
        &[
            ("RUSTUP_TOOLCHAIN", VERUS_TOOLCHAIN),
            ("CARGO_BUILD_TARGET", TARGET),
        ],
    )
    .current_dir(root)
    .output()
    .context("failed to run cargo metadata for vstd")?;
    if !output.status.success() {
        bail!(
            "cargo metadata for vstd failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let metadata: Value =
        serde_json::from_slice(&output.stdout).context("invalid vstd cargo metadata JSON")?;
    let matches = metadata
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|package_value| {
            package_value.get("name").and_then(Value::as_str) == Some("vstd")
                && package_value.get("version").and_then(Value::as_str) == Some(VSTD_VERSION)
        })
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        bail!(
            "expected one vstd {VSTD_VERSION} package in cargo metadata, found {}",
            matches.len()
        );
    }
    let source = matches[0]
        .get("source")
        .and_then(Value::as_str)
        .context("vstd package in cargo metadata has no source")?;
    if source != CRATES_IO {
        bail!("vstd source mismatch: observed `{source}`, expected `{CRATES_IO}`");
    }
    Ok(source.to_string())
}

fn inspect_cargo(
    workspace: &Workspace,
    package: &VerifiedPackage,
) -> anyhow::Result<CargoObservation> {
    let features = package.features.join(",");
    let args = vec![
        "tree".to_string(),
        "--locked".to_string(),
        "-p".to_string(),
        package.name.clone(),
        "--target".to_string(),
        TARGET.to_string(),
        "--edges".to_string(),
        "normal,build".to_string(),
        "--prefix".to_string(),
        "depth".to_string(),
        "--depth".to_string(),
        "1".to_string(),
        "--format".to_string(),
        "|{p}|{f}".to_string(),
        "--no-dedupe".to_string(),
        "--color".to_string(),
        "never".to_string(),
        "--features".to_string(),
        features,
    ];
    let output = command_with_env(
        "cargo",
        &args,
        &[
            ("RUSTUP_TOOLCHAIN", VERUS_TOOLCHAIN),
            ("CARGO_BUILD_TARGET", TARGET),
            ("CARGO_TERM_COLOR", "never"),
        ],
    )
    .current_dir(&workspace.root)
    .output()
    .context("failed to run cargo tree")?;
    if !output.status.success() {
        bail!(
            "cargo tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let root_line = lines
        .first()
        .context("cargo tree emitted no package metadata")?;
    let root_parts = root_line.split('|').collect::<Vec<_>>();
    if root_parts.len() != 3 || root_parts[0] != "0" {
        bail!("unexpected cargo tree root row: `{root_line}`");
    }
    let root_header = format!(
        "{} v{} ({})",
        package.name,
        package.version,
        package.manifest_dir.display()
    );
    if root_parts[1] != root_header {
        bail!(
            "cargo tree resolved {} instead of expected {}",
            root_parts[1],
            root_header
        );
    }
    let observed_features = root_parts[2]
        .split(',')
        .map(str::trim)
        .filter(|feature| !feature.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    if !observed_features.iter().any(|feature| feature == "verus") {
        bail!("cargo tree did not enable the `verus` feature");
    }
    for feature in &package.features {
        if !observed_features.contains(feature) {
            bail!("cargo tree did not enable declared verification feature `{feature}`");
        }
    }
    let vstd_rows = lines
        .iter()
        .filter(|line| {
            line.split('|')
                .nth(1)
                .is_some_and(|header| header.starts_with("vstd v"))
        })
        .collect::<Vec<_>>();
    if vstd_rows.len() != 1 {
        bail!(
            "cargo tree expected exactly one vstd dependency, found {}",
            vstd_rows.len()
        );
    }
    let vstd_row = vstd_rows[0];
    let vstd_parts = vstd_row.split('|').collect::<Vec<_>>();
    if vstd_parts.len() != 3 || vstd_parts[0] != "1" {
        bail!("unexpected vstd cargo tree row: `{vstd_row}`");
    }
    let provider = vstd_parts[1]
        .strip_prefix("vstd v")
        .context("cargo tree vstd row does not include a version")?;
    let vstd_version = provider
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    if vstd_version != VSTD_VERSION {
        bail!("vstd version mismatch: observed `{vstd_version}`, expected `{VSTD_VERSION}`");
    }
    let mut vstd_features = vstd_parts[2]
        .split(',')
        .map(str::trim)
        .filter(|feature| !feature.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    vstd_features.sort();
    if vstd_features != ["alloc".to_string()] {
        bail!(
            "vstd feature mismatch: observed {:?}, expected-only [\"alloc\"]",
            vstd_features
        );
    }
    let vstd_source = cargo_vstd_source(&workspace.root, package)?;
    Ok(CargoObservation {
        features: observed_features,
        vstd_version,
        vstd_source,
        vstd_features,
    })
}

fn timeout_duration() -> Duration {
    let seconds = env::var("TG_VERIFY_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(3600);
    Duration::from_secs(seconds)
}

#[cfg(target_os = "linux")]
fn kill_process_group(pid: u32) -> std::io::Result<()> {
    let Some(pid) = rustix::process::Pid::from_raw(pid as i32) else {
        return Ok(());
    };
    rustix::process::kill_process_group(pid, rustix::process::Signal::KILL)
        .map_err(std::io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn kill_process_group(_pid: u32) -> std::io::Result<()> {
    Ok(())
}

fn execute_verus(
    workspace: &Workspace,
    tools: &ToolEnvironment,
    package_dir: &Path,
    target_dir: &Path,
    args: &[String],
) -> anyhow::Result<Execution> {
    let stdout_path = package_dir.join("stdout.log");
    let stderr_path = package_dir.join("stderr.log");
    let stdout_file = File::create(&stdout_path)
        .with_context(|| format!("cannot create {}", stdout_path.display()))?;
    let stderr_file = File::create(&stderr_path)
        .with_context(|| format!("cannot create {}", stderr_path.display()))?;
    let envs: Vec<(String, OsString)> = vec![
        (
            "RUSTUP_TOOLCHAIN".to_string(),
            OsString::from(VERUS_TOOLCHAIN),
        ),
        ("CARGO_BUILD_TARGET".to_string(), OsString::from(TARGET)),
        (
            "CARGO_TARGET_DIR".to_string(),
            target_dir.as_os_str().to_os_string(),
        ),
        (
            "VERUS_Z3_PATH".to_string(),
            tools.z3.as_os_str().to_os_string(),
        ),
        ("CARGO_TERM_COLOR".to_string(), OsString::from("never")),
    ];
    let mut command = Command::new("cargo");
    let program_args = args
        .split_first()
        .filter(|(program, _)| *program == "cargo")
        .map(|(_, rest)| rest)
        .unwrap_or(args);
    command
        .args(program_args)
        .current_dir(&workspace.root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    for (key, value) in envs {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("failed to start `cargo verus verify`")?;
    let deadline = Instant::now() + timeout_duration();
    let mut timed_out = false;
    let exit_status;
    loop {
        if let Some(status) = child
            .try_wait()
            .context("failed while waiting for cargo verus")?
        {
            exit_status = status.code();
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let pid = child.id();
            let _ = kill_process_group(pid);
            let _ = child.kill();
            let status = child
                .wait()
                .context("failed to reap timed out cargo verus")?;
            exit_status = status.code();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut stdout = String::new();
    let mut stderr = String::new();
    File::open(&stdout_path)
        .and_then(|mut file| file.read_to_string(&mut stdout).map(|_| ()))
        .with_context(|| format!("cannot read {}", stdout_path.display()))?;
    File::open(&stderr_path)
        .and_then(|mut file| file.read_to_string(&mut stderr).map(|_| ()))
        .with_context(|| format!("cannot read {}", stderr_path.display()))?;
    Ok(Execution {
        exit_status,
        timed_out,
        stdout,
        stderr,
        stdout_path,
        stderr_path,
    })
}

struct ReportParts<'a> {
    package: &'a VerifiedPackage,
    ok: bool,
    findings: Vec<Finding>,
    properties: &'a [PropertyReport],
    verified_functions: &'a [String],
    trust_uses: &'a [String],
    exclusion_sites: &'a [String],
    run_source: Option<&'a SourceSnapshot>,
    source_before: Option<&'a SourceSnapshot>,
    source_after: Option<&'a SourceSnapshot>,
    stale_source: bool,
    elapsed_seconds: f64,
    command: &'a [String],
    environment: Value,
    observed: Value,
}

fn build_report(parts: ReportParts<'_>) -> Value {
    let ReportParts {
        package,
        ok,
        findings,
        properties,
        verified_functions,
        trust_uses,
        exclusion_sites,
        run_source,
        source_before,
        source_after,
        stale_source,
        elapsed_seconds,
        command,
        environment,
        observed,
    } = parts;
    json!({
        "tool": "verus",
        "package": package.name,
        "version": package.version,
        "ok": ok,
        "findings": findings,
        "properties": properties,
        "verified_functions": verified_functions,
        "trust_uses": trust_uses,
        "exclusion_sites": exclusion_sites,
        "excluded": package.exclusions,
        "run_source": run_source,
        "source": source_before,
        "source_after": source_after,
        "stale_source": stale_source,
        "elapsed_seconds": elapsed_seconds,
        "command": command,
        "environment": environment,
        "observed": observed,
    })
}

fn environment_json(tools: &ToolEnvironment) -> Value {
    json!({
        "target": TARGET,
        "toolchain": VERUS_TOOLCHAIN,
        "verus": tools.verus,
        "verus_version": tools.verus_version,
        "z3": tools.z3,
        "z3_version": tools.z3_version,
        "rustc_version": tools.rustc_version,
    })
}

fn write_report(package_dir: &Path, report_value: &Value) -> anyhow::Result<()> {
    let report_path = package_dir.join("report.json");
    report::write_report(&report_path, report_value)
}

fn planned_command(package: &VerifiedPackage) -> Vec<String> {
    vec![
        "cargo".to_string(),
        "verus".to_string(),
        "verify".to_string(),
        "-p".to_string(),
        package.name.clone(),
        "--features".to_string(),
        package.features.join(","),
        "--locked".to_string(),
        "--fwd-verus-args-to".to_string(),
        "roots".to_string(),
        "--".to_string(),
        "--no-cheating".to_string(),
        "--output-json".to_string(),
    ]
}

pub fn write_source_failure_report(
    package: &VerifiedPackage,
    run_dir: &Path,
    run_source: Option<&SourceSnapshot>,
    observed_source: Option<&SourceSnapshot>,
    finding: Finding,
    reason: &str,
    elapsed_seconds: f64,
) -> anyhow::Result<Value> {
    let package_dir = run_dir.join(&package.name);
    fs::create_dir_all(&package_dir).with_context(|| {
        format!(
            "cannot create package report directory {}",
            package_dir.display()
        )
    })?;
    let command = planned_command(package);
    let audit = source_audit::audit_source(package);
    let mut evaluation = evaluation::evaluate(package, &audit, None, "", "");
    evaluation.findings.push(finding);
    evaluation.findings.sort();
    evaluation.findings.dedup();
    let value = build_report(ReportParts {
        package,
        ok: false,
        findings: evaluation.findings.clone(),
        properties: &evaluation.properties,
        verified_functions: &evaluation.verified_functions,
        trust_uses: &evaluation.trust_uses,
        exclusion_sites: &evaluation.exclusion_sites,
        run_source,
        source_before: observed_source,
        source_after: observed_source,
        stale_source: true,
        elapsed_seconds,
        command: &command,
        environment: json!({}),
        observed: json!({"executed": false, "reason": reason}),
    });
    write_report(&package_dir, &value)?;
    Ok(value)
}

pub fn run_package(
    workspace: &Workspace,
    package: &VerifiedPackage,
    run_dir: &Path,
    run_source: &SourceSnapshot,
) -> anyhow::Result<Value> {
    let started = Instant::now();
    let package_dir = run_dir.join(&package.name);
    fs::create_dir_all(&package_dir).with_context(|| {
        format!(
            "cannot create package report directory {}",
            package_dir.display()
        )
    })?;
    let command = planned_command(package);

    let source_before = match environment::source_snapshot(&workspace.root) {
        Ok(snapshot) => {
            if &snapshot != run_source {
                return write_source_failure_report(
                    package,
                    run_dir,
                    Some(run_source),
                    Some(&snapshot),
                    Finding::new(
                        "stale",
                        format!(
                            "source changed before verifying {} relative to run source snapshot",
                            package.name
                        ),
                    ),
                    "stale-source",
                    started.elapsed().as_secs_f64(),
                );
            }
            snapshot
        }
        Err(error) => {
            return write_source_failure_report(
                package,
                run_dir,
                Some(run_source),
                None,
                Finding::new(
                    "incomplete",
                    format!(
                        "cannot capture source snapshot before verifying {}: {error:#}",
                        package.name
                    ),
                ),
                "source-snapshot-failed",
                started.elapsed().as_secs_f64(),
            );
        }
    };

    let audit = source_audit::audit_source(package);
    let mut evaluation = evaluation::evaluate(package, &audit, None, "", "");
    let tools = environment::discover_tools(&workspace.root);
    if let Err(error) = &tools {
        evaluation.findings.push(Finding::new(
            environment::tool_error_category(error),
            format!("Verus toolchain unavailable: {error:#}"),
        ));
    }
    if !evaluation.findings.is_empty() {
        evaluation.findings.sort();
        evaluation.findings.dedup();
        let environment = tools
            .as_ref()
            .map(environment_json)
            .unwrap_or_else(|_| json!({}));
        let reason = if evaluation
            .findings
            .iter()
            .any(|finding| finding.category == "tool-missing")
        {
            "tool-missing"
        } else if !audit.findings.is_empty() || !audit.trust_uses.is_empty() {
            "source audit failed"
        } else {
            "configuration"
        };
        let value = build_report(ReportParts {
            package,
            ok: false,
            findings: evaluation.findings.clone(),
            properties: &evaluation.properties,
            verified_functions: &evaluation.verified_functions,
            trust_uses: &evaluation.trust_uses,
            exclusion_sites: &evaluation.exclusion_sites,
            run_source: Some(run_source),
            source_before: Some(&source_before),
            source_after: Some(&source_before),
            stale_source: false,
            elapsed_seconds: started.elapsed().as_secs_f64(),
            command: &command,
            environment,
            observed: json!({"executed": false, "reason": reason}),
        });
        write_report(&package_dir, &value)?;
        return Ok(value);
    }
    let tools = tools.expect("tool discovery succeeded without findings");

    let cargo_observation = match inspect_cargo(workspace, package) {
        Ok(observation) => observation,
        Err(error) => {
            evaluation.findings.push(Finding::new(
                "invalid",
                format!("Cargo verification configuration rejected: {error:#}"),
            ));
            let value = build_report(ReportParts {
                package,
                ok: false,
                findings: evaluation.findings.clone(),
                properties: &evaluation.properties,
                verified_functions: &evaluation.verified_functions,
                trust_uses: &evaluation.trust_uses,
                exclusion_sites: &evaluation.exclusion_sites,
                run_source: Some(run_source),
                source_before: Some(&source_before),
                source_after: Some(&source_before),
                stale_source: false,
                elapsed_seconds: started.elapsed().as_secs_f64(),
                command: &command,
                environment: environment_json(&tools),
                observed: json!({"executed": false, "reason": "cargo-config"}),
            });
            write_report(&package_dir, &value)?;
            return Ok(value);
        }
    };

    let target_dir = match tempfile::Builder::new()
        .prefix("tg-verify-target-")
        .tempdir()
    {
        Ok(directory) => directory,
        Err(error) => {
            evaluation.findings.push(Finding::new(
                "incomplete",
                format!("cannot create isolated Cargo target directory: {error:#}"),
            ));
            let value = build_report(ReportParts {
                package,
                ok: false,
                findings: evaluation.findings.clone(),
                properties: &evaluation.properties,
                verified_functions: &evaluation.verified_functions,
                trust_uses: &evaluation.trust_uses,
                exclusion_sites: &evaluation.exclusion_sites,
                run_source: Some(run_source),
                source_before: Some(&source_before),
                source_after: Some(&source_before),
                stale_source: false,
                elapsed_seconds: started.elapsed().as_secs_f64(),
                command: &command,
                environment: environment_json(&tools),
                observed: json!({"executed": false, "reason": "target-dir-failed"}),
            });
            write_report(&package_dir, &value)?;
            return Ok(value);
        }
    };
    let execution =
        match execute_verus(workspace, &tools, &package_dir, target_dir.path(), &command) {
            Ok(execution) => execution,
            Err(error) => {
                let category = if error.to_string().contains("failed to start") {
                    "tool-missing"
                } else {
                    "invalid"
                };
                evaluation.findings.push(Finding::new(
                    category,
                    format!("Verus execution failed: {error:#}"),
                ));
                let value = build_report(ReportParts {
                    package,
                    ok: false,
                    findings: evaluation.findings.clone(),
                    properties: &evaluation.properties,
                    verified_functions: &evaluation.verified_functions,
                    trust_uses: &evaluation.trust_uses,
                    exclusion_sites: &evaluation.exclusion_sites,
                    run_source: Some(run_source),
                    source_before: Some(&source_before),
                    source_after: Some(&source_before),
                    stale_source: false,
                    elapsed_seconds: started.elapsed().as_secs_f64(),
                    command: &command,
                    environment: environment_json(&tools),
                    observed: json!({"executed": false, "reason": "spawn-failed"}),
                });
                write_report(&package_dir, &value)?;
                return Ok(value);
            }
        };

    let tool_missing_markers = [
        "no such command: `verus`",
        "no such command: verus",
        "no such subcommand: verus",
        "verus: required rust toolchain",
        "verus: command not found",
        "could not find `verus`",
    ];
    if tool_missing_markers
        .iter()
        .any(|marker| execution.stderr.to_lowercase().contains(marker))
    {
        evaluation.findings.push(Finding::new(
            "tool-missing",
            format!("cargo verus is unavailable: {}", execution.stderr.trim()),
        ));
    }
    if execution.timed_out {
        evaluation
            .findings
            .push(Finding::new("incomplete", "Verus verification timed out"));
    }
    let parsed = match report_parse::parse_root_report(&execution.stdout) {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            evaluation.findings.push(Finding::new(
                "incomplete",
                format!("cannot parse Verus root JSON: {error}"),
            ));
            None
        }
    };
    let mut results_evaluation = evaluation::evaluate(
        package,
        &audit,
        parsed.as_ref(),
        &execution.stdout,
        &execution.stderr,
    );
    // Preserve findings gathered before `evaluate` (timeout, tool-missing, parse).
    for finding in evaluation.findings {
        if !results_evaluation.findings.contains(&finding) {
            results_evaluation.findings.push(finding);
        }
    }
    if execution.exit_status != Some(0)
        && !results_evaluation.findings.iter().any(|finding| {
            ["counterexample", "incomplete", "unproved"].contains(&finding.category.as_str())
        })
    {
        let category = if execution.exit_status == Some(101) {
            "unproved"
        } else {
            "incomplete"
        };
        results_evaluation.findings.push(Finding::new(
            category,
            format!("cargo verus exited with status {:?}", execution.exit_status),
        ));
    }
    results_evaluation.findings.sort();
    results_evaluation.findings.dedup();

    let mut stale_source = false;
    let source_after = match environment::source_snapshot(&workspace.root) {
        Ok(snapshot) => {
            if &snapshot != run_source || snapshot != source_before {
                stale_source = true;
                results_evaluation.findings.push(Finding::new(
                    "stale",
                    "source changed while Verus verification was running",
                ));
            }
            Some(snapshot)
        }
        Err(error) => {
            stale_source = true;
            results_evaluation.findings.push(Finding::new(
                "incomplete",
                format!("cannot capture source snapshot after verification: {error:#}"),
            ));
            None
        }
    };
    results_evaluation.findings.sort();
    results_evaluation.findings.dedup();

    let ok = results_evaluation.findings.is_empty();
    let elapsed_seconds = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    let observed = json!({
        "executed": true,
        "features": cargo_observation.features,
        "vstd": {
            "version": cargo_observation.vstd_version,
            "source": cargo_observation.vstd_source,
            "features": cargo_observation.vstd_features,
        },
        "exit_status": execution.exit_status,
        "timed_out": execution.timed_out,
        "stdout_path": execution.stdout_path,
        "stderr_path": execution.stderr_path,
        "verus_json_present": parsed.is_some(),
    });
    let value = build_report(ReportParts {
        package,
        ok,
        findings: results_evaluation.findings.clone(),
        properties: &results_evaluation.properties,
        verified_functions: &results_evaluation.verified_functions,
        trust_uses: &results_evaluation.trust_uses,
        exclusion_sites: &results_evaluation.exclusion_sites,
        run_source: Some(run_source),
        source_before: Some(&source_before),
        source_after: source_after.as_ref(),
        stale_source,
        elapsed_seconds,
        command: &command,
        environment: environment_json(&tools),
        observed,
    });
    write_report(&package_dir, &value)?;
    drop(target_dir);
    Ok(value)
}
