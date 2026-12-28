use std::process::Command as ProcessCommand;

use anyhow::Context;
use clap::{Args, Subcommand};

use crate::support::process::ProcessExt;

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Run selected Jenkins checks sequentially
    Test(TestArgs),
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestArgs {
    /// Select a daily group, starry-apps, axvisor-nightly, or benchmarks
    #[arg(long, value_name = "GROUP", conflicts_with = "manifests")]
    pub(crate) group: Option<String>,

    /// Select a TOML file relative to scripts/jenkins/checks (repeatable)
    #[arg(long = "manifest", value_name = "FILE")]
    pub(crate) manifests: Vec<String>,

    /// Include checks that require physical board hardware
    #[arg(long)]
    pub(crate) include_board: bool,

    /// List the selected checks without running commands
    #[arg(long)]
    pub(crate) list: bool,
}

pub(crate) fn run(command: Command) -> anyhow::Result<()> {
    let Command::Test(args) = command;
    let root = crate::context::workspace_root_path()?;
    let mut runner = ProcessCommand::new("python3");
    runner
        .current_dir(root)
        .arg("scripts/jenkins/planning/local_ci.py");
    if let Some(group) = args.group {
        runner.arg("--group").arg(group);
    }
    for manifest in args.manifests {
        runner.arg("--manifest").arg(manifest);
    }
    if args.include_board {
        runner.arg("--include-board");
    }
    if args.list {
        runner.arg("--list");
    }
    runner
        .exec()
        .context("failed to execute local Jenkins checks")?;
    Ok(())
}
