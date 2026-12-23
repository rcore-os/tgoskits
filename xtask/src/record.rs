//! Observe repository executions even when the dashboard is offline.
use std::{
    env, fs,
    io::Write,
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
    let mut command = tokio::process::Command::new(env::current_exe()?);
    command
        .args(env::args_os().skip(1))
        .env("TG_EXECUTION_DIR", &dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Tell the child that the piped stdio replaced a real terminal (as opposed
    // to a user-installed pipe such as `| tee`). Interactive serial sessions
    // use this to re-attach their terminal; see `restore_terminal_stdout`.
    {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            command.env("TG_EXECUTION_PIPED_FROM_TTY", "1");
        }
    }
    if args.iter().any(|s| s == "qemu") && env::var_os("OSTOOL_SERVICE_DIR").is_none() {
        command.env("OSTOOL_SERVICE_DIR", dir.join("service"));
    }
    let gui = env::var("TG_RUN_SOURCE").as_deref() == Ok("gui");
    if gui {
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
    let mut meta = json!({"id":id,"args":args,"pid":pid,"start":start,"source":source,"started":now(),"reference":env::var("TG_TASK_REF").ok()});
    let publish = |value: &serde_json::Value| -> std::io::Result<()> {
        fs::write(dir.join("run.tmp"), value.to_string())?;
        fs::rename(dir.join("run.tmp"), dir.join("run.json"))
    };
    publish(&meta)?;
    let mut child = command.spawn()?;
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
        status=child.wait()=>break status.ok().and_then(|s|s.code()).unwrap_or(1),
        _=tokio::time::sleep(Duration::from_millis(300)),if gui&&!canceled=>{
        if dir.join("cancel").exists()&&let Some(group)=child.id().and_then(|id|rustix::process::Pid::from_raw(id as i32)){
        canceled=rustix::process::kill_process_group(group,rustix::process::Signal::INT).is_ok();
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
