//! Offline Mock Anthropic API harness and scenario runner for StarryOS Pi tests.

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
    let mut pi_bin = std::env::var("PI_BIN").unwrap_or_else(|_| "pi".to_string());

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workdir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--workdir requires a directory path".to_string())?;
                workdir = Some(PathBuf::from(val));
            }
            "--pi-bin" => {
                pi_bin = args
                    .next()
                    .ok_or_else(|| "--pi-bin requires an executable path".to_string())?;
            }
            other => {
                return Err(format!("unknown {subcmd} option: {other}"));
            }
        }
    }

    Ok((workdir, pi_bin))
}

fn dispatch() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let Some(subcmd) = args.next() else {
        return Err("usage: pi-runner <l2|l3|l4> [options]".to_string());
    };

    match subcmd.as_str() {
        "l2" => {
            let (workdir, pi_bin) = parse_common_args("l2", args)?;
            l2::run_l2(workdir, &pi_bin)
        }
        "l3" => {
            let (workdir, pi_bin) = parse_common_args("l3", args)?;
            l3::run_l3(workdir, &pi_bin)
        }
        "l4" => {
            let (workdir, pi_bin) = parse_common_args("l4", args)?;
            l4::run_l4(workdir, &pi_bin)
        }
        other => Err(format!(
            "unknown subcommand '{other}'; expected 'l2', 'l3', or 'l4'"
        )),
    }
}

fn main() -> ExitCode {
    if let Err(err) = dispatch() {
        eprintln!("pi-runner error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
