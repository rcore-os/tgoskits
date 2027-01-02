use std::{
    fs,
    path::Path,
    process::{Command as ProcessCommand, Stdio},
};

use anyhow::{Context, ensure};
use clap::{Args, FromArgMatches, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};

const PROTOCOL_VERSION: u32 = 1;
const SYSTEMS: &[&str] = &["arceos", "starry", "axvisor"];

#[derive(Subcommand)]
enum Command {
    /// Run selected CI checks sequentially
    Test(TestArgs),
    /// Validate product catalogs and all CI system routes without running tests
    Check,
}

#[derive(Args)]
struct TestArgs {
    /// Select a regular manifest or group, `all` (default: regular checks), or `benchmarks`
    #[arg(long, value_name = "GROUP", conflicts_with = "manifests")]
    group: Option<String>,

    /// Select a manifest under .github/ci/checks, including nightly manifests (repeatable)
    #[arg(long = "manifest", value_name = "FILE")]
    manifests: Vec<String>,

    /// Include self-hosted checks that require physical board hardware
    #[arg(long)]
    include_board: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    schema_version: u32,
    count: usize,
}

pub(crate) fn command_tree() -> clap::Command {
    Command::augment_subcommands(
        clap::Command::new("ci")
            .about("Validate or reproduce repository CI checks")
            .subcommand_required(true)
            .arg_required_else_help(true),
    )
}

pub(crate) fn run(root: &Path, matches: &clap::ArgMatches) -> anyhow::Result<()> {
    let matches = matches
        .subcommand_matches("ci")
        .context("missing ci action")?;
    match Command::from_arg_matches(matches)? {
        Command::Test(args) => run_test(root, args),
        Command::Check => run_check(root),
    }
}

fn run_test(root: &Path, args: TestArgs) -> anyhow::Result<()> {
    let mut command = ProcessCommand::new("python3");
    command.args(["tools/ci/ci_local.py", "test"]);
    if let Some(group) = args.group {
        command.arg(format!("--group={group}"));
    }
    for manifest in args.manifests {
        command.arg(format!("--manifest={manifest}"));
    }
    if args.include_board {
        command.arg("--include-board");
    }
    let count = run_helper(root, &mut command, None)?;
    println!("all {count} CI check(s) passed");
    Ok(())
}

fn run_check(root: &Path) -> anyhow::Result<()> {
    let records = axbuild::check_test_catalog(root, SYSTEMS)?;
    axbuild::check_app_catalog(root)?;
    let records: Vec<_> = records
        .iter()
        .map(|record| {
            json!({
                "os": record.os,
                "env": record.env,
                "target": record.target,
                "tier": record.tier,
                "resource": record.resource,
                "id": record.id,
                "variant": record.variant,
                "requires": record.requires,
            })
        })
        .collect();
    let request = json!({ "schema_version": PROTOCOL_VERSION, "records": records });
    let mut command = ProcessCommand::new("python3");
    command.args(["tools/ci/ci_local.py", "check"]);
    let count = run_helper(root, &mut command, Some(request))?;
    println!("product catalogs and {count} CI system route(s) passed");
    Ok(())
}

fn run_helper(
    root: &Path,
    command: &mut ProcessCommand,
    request: Option<Value>,
) -> anyhow::Result<usize> {
    // Keep the protocol separate from stdout/stderr, which belong to the checks.
    let scratch = tempfile::tempdir().context("create CI protocol directory")?;
    let result = scratch.path().join("result.json");
    command
        .current_dir(root)
        .arg(format!("--protocol={PROTOCOL_VERSION}"))
        .arg("--result")
        .arg(&result);
    if request.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .spawn()
        .context("start CI helper (requires Python 3.11 or newer)")?;
    let sent = if let Some(request) = request {
        child
            .stdin
            .take()
            .context("CI helper stdin unavailable")
            .and_then(|stdin| serde_json::to_writer(stdin, &request).context("send CI catalog"))
    } else {
        Ok(())
    };
    let status = child.wait().context("wait for CI helper")?;
    ensure!(status.success(), "CI helper exited with {status}");
    sent?;
    let response: Response =
        serde_json::from_slice(&fs::read(result).context("read CI helper result")?)
            .context("decode CI helper result")?;
    ensure!(
        response.schema_version == PROTOCOL_VERSION,
        "unsupported CI helper result version {}",
        response.schema_version
    );
    ensure!(response.count > 0, "CI helper did not check anything");
    Ok(response.count)
}
