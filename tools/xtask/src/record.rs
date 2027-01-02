//! Observe repository executions even when the dashboard is offline.
use std::{
    env, fs,
    io::{IsTerminal, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

pub fn read_only(args: &[String]) -> bool {
    matches!(args, [test, action, ..] if matches!(test.as_str(), "test" | "app" | "ci") && matches!(action.as_str(), "check" | "help"))
        || matches!(args, [os, test, action, ..] if is_system(os) && matches!(test.as_str(), "test" | "app") && action == "help")
        || args.first().is_some_and(|arg| arg == "help")
        || args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| matches!(arg.as_str(), "--list" | "-l" | "--help" | "-h" | "--plan"))
}

pub fn axbuild_uses_qemu(args: &[String]) -> bool {
    match args {
        [command, kind, ..] if matches!(command.as_str(), "test" | "ktest" | "app") => {
            kind == "qemu"
        }
        [os, command, rest @ ..] if is_system(os) => {
            command == "qemu"
                || matches!(command.as_str(), "test" | "app")
                    && rest.first().is_some_and(|kind| kind == "qemu")
        }
        _ => false,
    }
}

pub fn selected(args: &[String]) -> bool {
    if env::var_os("TG_EXECUTION_DIR").is_some() {
        return false;
    }
    if args.get(1).is_some_and(|s| s == "app")
        && !args
            .get(2)
            .is_some_and(|s| matches!(s.as_str(), "qemu" | "board" | "build" | "run"))
    {
        return false;
    }
    match args.first().map(String::as_str) {
        Some(command) if is_system(command) || matches!(command, "experiment" | "hardware") => {
            args.get(1).is_some_and(|s| {
                matches!(
                    s.as_str(),
                    "run" | "build" | "test" | "qemu" | "board" | "uboot" | "replay" | "app"
                )
            })
        }
        Some("benchmark") => crate::benchmark::should_record(args),
        Some("app" | "test" | "clippy" | "ktest" | "cross-test" | "verify") => true,
        _ => false,
    }
}

fn is_system(arg: &str) -> bool {
    matches!(arg, "arceos" | "axvisor" | "axloader" | "starry")
}

/// Return an error only before launching a child, so recording failures never repeat a command.
pub async fn execute(root: &Path, args: &[String], axbuild_qemu: bool) -> Result<i32> {
    let id = env::var("TG_RUN_ID")
        .ok()
        .and_then(|v| Uuid::parse_str(&v).ok())
        .unwrap_or_else(Uuid::new_v4)
        .to_string();
    let dir = root.join(".tgos/runs").join(&id);
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir.parent().unwrap())?;
    fs::create_dir(&dir)?;
    let log = Arc::new(Mutex::new(fs::File::create(dir.join("output.log"))?));
    let mut command = tokio::process::Command::new(env::current_exe()?);
    command
        .args(env::args_os().skip(1))
        .env("TG_EXECUTION_DIR", &dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if (axbuild_qemu || crate::benchmark::command_requests_private_qemu_service(args))
        && !args.iter().any(|s| s == "--studio-request")
        && env::var_os("OSTOOL_SERVICE_DIR").is_none()
    {
        command.env("OSTOOL_SERVICE_DIR", dir.join("service"));
    }
    let gui = env::var("TG_RUN_SOURCE").as_deref() == Ok("gui");
    let managed = gui || env::var_os("TG_STUDIO_MANAGED").is_some();
    // The child sees a pipe on stdout. Only this parent can tell whether the
    // user started a foreground console. Never inherit a grant from a wrapper.
    command.env_remove("AXBUILD_QEMU_KEYBOARD");
    command.env_remove("OSTOOL_BOARD_KEYBOARD");
    if !managed && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        command.env("AXBUILD_QEMU_KEYBOARD", "1");
        if matches!(args, [os, action, ..]
            if matches!(os.as_str(), "arceos" | "starry" | "axvisor")
                && matches!(action.as_str(), "board" | "uboot"))
        {
            command.env("OSTOOL_BOARD_KEYBOARD", "1");
        }
    }
    if managed {
        command.process_group(0);
    }
    let pid = std::process::id();
    let stat = fs::read_to_string("/proc/self/stat")?;
    let start = stat
        .rsplit_once(')')
        .and_then(|(_, s)| s.split_whitespace().nth(19));
    let source = if gui {
        "gui"
    } else if env::var("TG_RUN_SOURCE").as_deref() == Ok("agent")
        || env::var_os("CODEX_THREAD_ID").is_some()
    {
        "agent"
    } else {
        "cli"
    };
    let workspace = fs::read(root.join(".tgos/studio/workspace.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|data| data["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()));
    let revision = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .filter(|r| r.status.success())
        .map(|r| String::from_utf8_lossy(&r.stdout).trim().to_owned());
    let mut meta = json!({
        "id":id,"managed":managed,"workspace":workspace,"commit":revision,"args":args,
        "pid":pid,"start":start,"source":source,"started":now(),
        "reference":env::var("TG_TASK_REF").ok()
    });
    let publish = |value: &serde_json::Value| -> std::io::Result<()> {
        fs::write(dir.join("run.tmp"), value.to_string())?;
        fs::rename(dir.join("run.tmp"), dir.join("run.json"))
    };
    publish(&meta)?;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            meta["ended"] = json!(now());
            meta["exit"] = json!(1);
            meta["error"] = json!(error.to_string());
            let _ = publish(&meta);
            eprintln!("启动失败: {error}");
            return Ok(1);
        }
    };
    let stdout = tokio::spawn(forward(
        child.stdout.take().expect("piped stdout"),
        tokio::io::stdout(),
        log.clone(),
    ));
    let stderr = tokio::spawn(forward(
        child.stderr.take().expect("piped stderr"),
        tokio::io::stderr(),
        log,
    ));
    let mut canceled = false;
    let code = loop {
        tokio::select! {
            status = child.wait() => break status.ok().and_then(|s|s.code()).unwrap_or(1),
            _ = tokio::time::sleep(Duration::from_millis(300)), if managed && !canceled => {
                if dir.join("cancel").exists()
                    && let Some(group) = child.id().and_then(|id|rustix::process::Pid::from_raw(id as i32))
                {
                    canceled = rustix::process::kill_process_group(group, rustix::process::Signal::INT).is_ok();
                }
            }
        }
    };
    let _ = tokio::join!(stdout, stderr);
    meta["ended"] = json!(now());
    meta["exit"] = json!(code);
    meta["canceled"] = json!(canceled);
    let _ = publish(&meta);
    Ok(code)
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

async fn forward(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    log: Arc<Mutex<fs::File>>,
) {
    let mut bytes = [0; 8192];
    while let Ok(n) = input.read(&mut bytes).await {
        if n == 0 {
            break;
        }
        if let Ok(mut file) = log.lock() {
            let _ = file.write_all(&bytes[..n]);
        }
        let _ = output.write_all(&bytes[..n]).await;
        let _ = output.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{axbuild_uses_qemu, read_only};

    #[test]
    fn test_routing_distinguishes_commands_from_selectors() {
        for (line, query, qemu) in [
            ("test", false, false),
            ("test --since qemu", false, false),
            ("test check", true, false),
            ("app check", true, false),
            ("ci check", true, false),
            ("app qemu --os starry --arch x86_64 --app git", false, true),
            ("app qemu --os axvisor --arch aarch64 --plan", true, true),
            ("app board --os starry --board lab --app qemu", false, false),
            (
                "test qemu --os starry --arch riscv64 --case qemu/a,qemu/b --case qemu/c",
                false,
                true,
            ),
            (
                "test qemu --os starry --arch riscv64 --plan --json",
                true,
                true,
            ),
            (
                "test board --os arceos --board lab --resource qemu",
                false,
                false,
            ),
            ("test board --os arceos --board lab --list", true, false),
            ("starry test qemu --arch riscv64", false, true),
            ("starry test qemu -l", true, true),
            (
                "hardware execute -- test qemu --os starry --arch riscv64",
                false,
                false,
            ),
        ] {
            let args = line
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(read_only(&args), query, "{line}");
            assert_eq!(axbuild_uses_qemu(&args), qemu, "{line}");
        }
    }
}
