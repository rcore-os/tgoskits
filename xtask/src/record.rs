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
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn selected(args: &[String]) -> bool {
    if env::var_os("TG_EXECUTION_DIR").is_some()
        || args
            .iter()
            .any(|s| matches!(s.as_str(), "--list" | "-l" | "--help" | "-h" | "--plan"))
    {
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
        Some("arceos" | "axvisor" | "starry" | "experiment" | "hardware") => {
            args.get(1).is_some_and(|s| {
                matches!(
                    s.as_str(),
                    "run" | "build" | "test" | "qemu" | "board" | "uboot" | "replay" | "app"
                )
            })
        }
        Some("test" | "clippy" | "ktest" | "cross-test") => true,
        _ => false,
    }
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

fn interactive_output(args: &[String]) -> Option<std::io::Result<(Stdio, fs::File)>> {
    if !args
        .iter()
        .any(|arg| matches!(arg.as_str(), "board" | "uboot"))
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
    {
        return None;
    }
    Some(open_pty_stdout())
}

fn open_pty_stdout() -> std::io::Result<(Stdio, fs::File)> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::CLOEXEC | OpenptFlags::NOCTTY)?;
    unlockpt(&master)?;
    let slave = ioctl_tiocgptpeer(&master, OpenptFlags::RDWR | OpenptFlags::CLOEXEC)?;
    Ok((Stdio::from(slave), fs::File::from(master)))
}

/// Return an error only before launching a child, so recording failures never repeat a command.
pub async fn execute(root: &Path, args: &[String]) -> Result<i32> {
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
    let gui = env::var("TG_RUN_SOURCE").as_deref() == Ok("gui");
    let managed = gui || env::var_os("TG_STUDIO_MANAGED").is_some();
    let (stdout_stdio, pty_reader) = if managed {
        (Stdio::piped(), None)
    } else {
        match interactive_output(args) {
            None => (Stdio::piped(), None),
            Some(Ok((stdout, reader))) => (stdout, Some(reader)),
            Some(Err(error)) => {
                eprintln!("无法创建交互串口 PTY，串口键盘输入将不可用: {error}");
                (Stdio::piped(), None)
            }
        }
    };
    let mut command = tokio::process::Command::new(env::current_exe()?);
    command
        .args(env::args_os().skip(1))
        .env("TG_EXECUTION_DIR", &dir)
        .stdout(stdout_stdio)
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if args.iter().any(|s| s == "qemu")
        && !args.iter().any(|s| s == "--studio-request")
        && env::var_os("OSTOOL_SERVICE_DIR").is_none()
    {
        command.env("OSTOOL_SERVICE_DIR", dir.join("service"));
    }
    command.env_remove("AXBUILD_QEMU_KEYBOARD");
    if !managed && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        command.env("AXBUILD_QEMU_KEYBOARD", "1");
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
    // Drop the command's parent-side PTY slave so the master reader observes
    // EOF when the child exits instead of keeping the interactive session open.
    drop(command);
    let stdout = if let Some(reader) = pty_reader {
        tokio::spawn(forward(
            tokio::fs::File::from_std(reader),
            tokio::io::stdout(),
            log.clone(),
        ))
    } else {
        tokio::spawn(forward(
            child.stdout.take().expect("piped stdout"),
            tokio::io::stdout(),
            log.clone(),
        ))
    };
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
