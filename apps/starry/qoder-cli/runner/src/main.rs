//! Offline loopback mock Qoder backend and non-interactive runner for StarryOS tests.

mod http;
mod l2;
mod l3;
mod mock;

use std::{path::PathBuf, process::ExitCode};

fn dispatch() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let Some(subcmd) = args.next() else {
        return Err(
            "usage: qoder-cli-runner <l2|l3> [--workdir <dir>] [--qoder-bin <path>]".to_string(),
        );
    };
    if !matches!(subcmd.as_str(), "l2" | "l3") {
        return Err(format!(
            "unknown subcommand '{subcmd}'; expected 'l2' or 'l3'"
        ));
    }

    let mut workdir = None;
    let mut qoder_bin = std::env::var("QODER_BIN").unwrap_or_else(|_| "qodercli".to_string());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workdir" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--workdir requires a directory path".to_string())?;
                workdir = Some(PathBuf::from(val));
            }
            "--qoder-bin" => {
                qoder_bin = args
                    .next()
                    .ok_or_else(|| "--qoder-bin requires an executable path".to_string())?;
            }
            other => return Err(format!("unknown {subcmd} option: {other}")),
        }
    }
    if subcmd == "l3" {
        l3::run(workdir, &qoder_bin)?;
        println!("STARRY_QODER_L3_PASSED");
        return Ok(());
    }
    let stats = l2::run_l2_checked(workdir, &qoder_bin)?;
    println!(
        "L2_MOCK_STATS: token_exchange={} userinfo={} model_list={} inference_requests={} \
         write_verified={} bash_verified={} other_requests={}",
        stats.token_exchange_requests,
        stats.userinfo_requests,
        stats.model_list_requests,
        stats.inference_requests,
        stats.write_result_verified,
        stats.bash_result_verified,
        stats.other_requests
    );
    println!("STARRY_QODER_L2_PASSED");
    Ok(())
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("qoder-cli-runner error: {err}");
            ExitCode::FAILURE
        }
    }
}
