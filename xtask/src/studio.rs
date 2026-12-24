//! Bind management calls to the toolchain that owns this Studio session.
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

pub(crate) fn dispatch(root: &Path, command: &std::ffi::OsStr, args: &[OsString]) -> Result<i32> {
    let action = args.first().and_then(|s| s.to_str()).unwrap_or("start");
    if command == "studio" && matches!(action, "prepare" | "upgrade" | "rollback") {
        return status(
            Command::new("python3")
                .arg(root.join("tools/hardware-kit/runtime.py"))
                .args(args),
        );
    }
    let mut process = if let Some(path) = env::var_os("TG_STUDIO_BIN") {
        Command::new(path)
    } else if installation()?.join("current/tg-studio").is_file() {
        Command::new(installation()?.join("current/tg-studio"))
    } else if command == "studio"
        && (action.starts_with('-') && action != "--help" && action != "-h"
            || matches!(action, "start" | "restart" | "connect"))
    {
        let current = installation()?.join("current/tg-studio");
        if !current.is_file() {
            let output = Command::new("python3")
                .arg(root.join("tools/hardware-kit/runtime.py"))
                .arg("prepare")
                .stdout(std::process::Stdio::null())
                .status()?;
            ensure!(output.success(), "Studio 安装失败");
        }
        Command::new(current)
    } else {
        let mut cargo = Command::new("cargo");
        cargo
            .args(["run", "--quiet", "-p", "tg-studio", "--"])
            .env("TG_XTASK", env::current_exe()?);
        cargo
    };
    status(process.arg(command).args(args))
}

fn installation() -> Result<PathBuf> {
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
        .context("缺少用户数据目录")?;
    Ok(data.join("tgos-studio"))
}

fn status(cmd: &mut Command) -> Result<i32> {
    Ok(cmd.status()?.code().unwrap_or(1))
}
