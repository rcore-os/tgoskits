//! Keep all children of an installed instance on the same host executables.
use std::{env, path::PathBuf, process::Command};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(crate) fn task() -> Result<PathBuf> {
    Ok(env::var_os("TG_XTASK")
        .map(PathBuf::from)
        .unwrap_or(env::current_exe()?.with_file_name("tg-xtask")))
}

pub(crate) fn runner() -> Result<Command> {
    let mut cmd = Command::new(task()?);
    cmd.env("TG_STUDIO_BIN", env::current_exe()?);
    let tools = env::current_exe()?.with_file_name("tools");
    if tools.is_dir() {
        let path = env::var_os("PATH").unwrap_or_default();
        cmd.env(
            "PATH",
            env::join_paths(std::iter::once(tools).chain(env::split_paths(&path)))?,
        );
    }
    Ok(cmd)
}

pub(crate) fn ostool() -> Result<Command> {
    let installed = env::current_exe()?.with_file_name("tools").join("ostool");
    Ok(Command::new(if installed.is_file() {
        installed
    } else {
        PathBuf::from("ostool")
    }))
}

pub(crate) fn doctor() -> Result<Value> {
    ensure!(crate::server::has_assets(), "缺少网页资源");
    let tool = ostool()?
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    let device = ostool()?
        .args(["studio", "--help"])
        .output()
        .is_ok_and(|o| o.status.success());
    let binary = env::current_exe()?;
    let manifest = binary.with_file_name("manifest.json");
    Ok(
        json!({"binary":binary,"runtime":if manifest.is_file(){crate::workspace::load(manifest)?}else{Value::Null},"xtask":task()?,"assets":true,"ostool":tool,"devices":device}),
    )
}

pub(crate) fn prepare(action: &str) -> Result<Value> {
    let script = env::current_exe()?.with_file_name("runtime.py");
    let script = if action == "rollback" && script.exists() {
        script
    } else {
        crate::workspace::Workspace::open()?
            .root
            .join("tools/hardware-kit/runtime.py")
    };
    let output = Command::new("python3")
        .arg(script)
        .arg(action)
        .stderr(std::process::Stdio::inherit())
        .output()?;
    ensure!(output.status.success(), "运行包准备失败");
    serde_json::from_slice(&output.stdout).context("无效的运行包信息")
}
