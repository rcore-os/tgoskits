//! Offline Mock Anthropic API harness and scenario runner for StarryOS Claude Code tests.

mod http;
mod json;
mod l2;
mod l3;
mod l4;
mod mock;
mod workdir;
use std::{path::PathBuf, process::ExitCode};

use starry_harness_terminal as pty;

fn parse_common_args<I>(subcmd: &str, mut args: I) -> Result<(Option<PathBuf>, String), String>
where
    I: Iterator<Item = String>,
{
    let mut workdir = None;
    let mut claude_bin = std::env::var("CLAUDE_BIN").unwrap_or_else(|_| "claude".to_string());

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workdir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--workdir requires a directory path".to_string())?;
                workdir = Some(PathBuf::from(val));
            }
            "--claude-bin" => {
                claude_bin = args
                    .next()
                    .ok_or_else(|| "--claude-bin requires an executable path".to_string())?;
            }
            other => {
                return Err(format!("unknown {subcmd} option: {other}"));
            }
        }
    }

    Ok((workdir, claude_bin))
}

fn dispatch() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let Some(subcmd) = args.next() else {
        return Err("usage: claude-code-runner <l2|l3|l4> [options]".to_string());
    };

    match subcmd.as_str() {
        "l2" => {
            let (workdir, claude_bin) = parse_common_args("l2", args)?;
            l2::run_l2(workdir, &claude_bin)
        }
        "l3" => {
            let (workdir, claude_bin) = parse_common_args("l3", args)?;
            l3::run_l3(workdir, &claude_bin)
        }
        "l4" => {
            let (workdir, claude_bin) = parse_common_args("l4", args)?;
            l4::run_l4(workdir, &claude_bin)
        }
        other => Err(format!(
            "unknown subcommand '{other}'; expected 'l2', 'l3', or 'l4'"
        )),
    }
}

fn main() -> ExitCode {
    if let Err(err) = dispatch() {
        eprintln!("claude-code-runner error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
