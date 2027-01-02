//! Read execution records independently of the process that started the run.
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    experiment::xtask,
    workspace::{Workspace, load},
};

pub(crate) fn directory(ws: &Workspace, id: &str) -> Result<PathBuf> {
    let dir = ws
        .root
        .join(".tgos/runs")
        .join(Uuid::parse_str(id)?.to_string());
    ensure!(dir.canonicalize()? == dir, "无效记录目录");
    Ok(dir)
}

pub(crate) fn attachment(ws: &Workspace, id: &str) -> Result<Option<String>> {
    let path = ws.runs().join(id);
    let wid = ws.id.to_string();
    if path.join("project.json").is_file() {
        ensure!(path.canonicalize()? == path, "无效设备目录");
        let project = load(path.join("project.json"))?;
        ensure!(
            project["workspace"] == wid && project["run_id"] == id,
            "运行不属于当前工作区"
        );
        let receipt = load(path.join("project.launch.receipt.json"))?;
        return Ok(Some(
            receipt["job_id"]
                .as_str()
                .context("缺少作业 ID")?
                .to_owned(),
        ));
    }
    let run = summary(ws, id)?;
    ensure!(run["workspace"] == wid, "运行不属于当前工作区");
    Ok(None)
}

pub(crate) fn summary(ws: &Workspace, id: &str) -> Result<Value> {
    let dir = directory(ws, id)?;
    let mut run = load(dir.join("run.json"))?;
    ensure!(
        run["id"] == id && (run["workspace"].is_null() || run["workspace"] == ws.id.to_string()),
        "无效记录"
    );
    if run["ended"].is_null() {
        let stat = fs::read_to_string(format!("/proc/{}/stat", run["pid"].as_u64().unwrap_or(0)))
            .unwrap_or_default();
        let ticks = stat
            .rsplit_once(')')
            .and_then(|(_, s)| s.split_whitespace().nth(19));
        run["active"] = json!(ticks.is_some() && ticks == run["start"].as_str());
    }
    if run["active"] == true && crate::video::available(&dir) {
        run["display"] = json!(true)
    }
    if let Some(job) = device_job(ws, &run) {
        run["job"] = json!(job);
    }
    run["uri"] = json!(format!("tgos://workspace/{}/run/{id}", ws.id));
    Ok(run)
}

fn device_job(ws: &Workspace, run: &Value) -> Option<Uuid> {
    if run["args"][0] == "experiment" && run["args"][1] == "run" {
        let id = run["id"].as_str()?;
        if ws
            .runs()
            .join(id)
            .join("project.launch.receipt.json")
            .is_file()
        {
            return attachment(ws, id).ok()??.parse().ok();
        }
        return None;
    }
    let arg = run["args"]
        .as_array()?
        .windows(2)
        .find(|pair| pair[0] == "--studio-request")?;
    let path = std::path::Path::new(arg[1].as_str()?);
    let id = path.parent()?.file_name()?.to_str()?.parse::<Uuid>().ok()?;
    if path != ws.runs().join(id.to_string()).join("project.json") {
        return None;
    }
    attachment(ws, &id.to_string()).ok()??.parse().ok()
}

pub fn list(ws: &Workspace) -> Result<Value> {
    let root = ws.root.join(".tgos/runs");
    if !root.exists() {
        return Ok(json!([]));
    }
    let mut rows: Vec<_> = fs::read_dir(root)?
        .flatten()
        .filter_map(|e| summary(ws, e.file_name().to_str()?).ok())
        .collect();
    rows.sort_by(|a, b| {
        b["started"]
            .as_f64()
            .partial_cmp(&a["started"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows.sort_by_key(|r| r["active"] != true);
    Ok(Value::Array(rows))
}

fn tail(path: PathBuf, offset: Option<u64>) -> Result<(String, u64)> {
    ensure!(!path.is_symlink(), "无效日志");
    let mut file = fs::File::open(path)?;
    let end = file.metadata()?.len();
    let from = offset.unwrap_or(end.saturating_sub(32768)).min(end);
    file.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    file.take(65536).read_to_end(&mut buf)?;
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        from + buf.len() as u64,
    ))
}
pub fn details(ws: &Workspace, id: &str, offset: Option<u64>) -> Result<Value> {
    let dir = directory(ws, id)?;
    let mut run = summary(ws, id)?;
    let (text, next) = tail(dir.join("output.log"), offset)?;
    let config = dir.join("config");
    if config.is_dir() && config.canonicalize()? == config {
        let mut files = json!({});
        for entry in fs::read_dir(config)?.flatten() {
            let file = entry.path();
            if file.extension().is_some_and(|e| e == "toml")
                && entry.file_type()?.is_file()
                && entry.metadata()?.len() <= 524288
            {
                files[entry.file_name().to_string_lossy().as_ref()] =
                    json!(fs::read_to_string(file)?);
            }
        }
        run["config"] = files;
    }
    run["repeatable"] = json!(dir.join("request.json").is_file());
    run["log"] = json!(text);
    run["offset"] = json!(next);
    let events = tail(dir.join("events.jsonl"), None).unwrap_or_default().0;
    run["events"] = Value::Array(
        events
            .lines()
            .filter_map(|s| serde_json::from_str(s).ok())
            .collect(),
    );
    Ok(run)
}
pub fn context(ws: &Workspace, id: &str) -> Result<Value> {
    details(ws, id, None)
}
pub fn cancel(ws: &Workspace, id: &str) -> Result<Value> {
    let run = summary(ws, id)?;
    ensure!(
        run["active"] == true && (run["managed"] == true || run["source"] == "gui"),
        "只能停止受管运行"
    );
    let cancel = directory(ws, id)?.join("cancel");
    if let Err(e) = fs::File::create_new(cancel)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    Ok(json!(true))
}

pub fn repeat(ws: &Workspace, id: &str) -> Result<Value> {
    let run = summary(ws, id)?;
    ensure!(
        run["source"] == "gui" && run["active"] != true,
        "请等待运行结束"
    );
    load(directory(ws, id)?.join("request.json"))
}
pub fn launch(
    ws: &Workspace,
    args: &[String],
    request: &Value,
    consoles: Option<&crate::console::Consoles>,
) -> Result<Value> {
    start(ws, args, request, consoles, None)
}
pub(crate) fn start(
    ws: &Workspace,
    args: &[String],
    request: &Value,
    consoles: Option<&crate::console::Consoles>,
    agent: Option<&str>,
) -> Result<Value> {
    let id = Uuid::new_v4().to_string();
    let _launch = crate::workspace::lock(&ws.home, "launch.lock")?;
    if let [group, _, name, ..] = args
        && group == "experiment"
    {
        ensure!(
            !list(ws)?
                .as_array()
                .context("运行记录无效")?
                .iter()
                .any(|r| r["active"] == true
                    && r["args"][0] == "experiment"
                    && r["args"][2] == *name),
            "实验正在运行，请查看已有会话"
        );
    }
    let consoles = match args {
        [group, action, name, ..] if group == "experiment" => {
            if action == "run" && crate::experiment::has_shell(ws, name)? {
                consoles
            } else {
                None
            }
        }
        // System tests use the same automated input policy in both CLI forms.
        [group, action, ..] if group != "test" && action == "qemu" => consoles,
        _ => None,
    };
    let mut command = xtask(ws)?;
    command.env_remove("AXBUILD_QEMU_SOCKET");
    let done = consoles
        .map(|hub| hub.prepare(id.clone(), &mut command))
        .transpose()?;
    command.env_remove("TG_TASK_REF");
    if let Some(reference) = agent.filter(|s| !s.is_empty()) {
        command.env("TG_TASK_REF", reference);
    }
    let mut child = command
        .args(args)
        .env(
            "TG_RUN_SOURCE",
            if agent.is_some() { "agent" } else { "gui" },
        )
        .env("TG_STUDIO_MANAGED", "1")
        .env("TG_RUN_ID", &id)
        .env_remove("TG_EXECUTION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
        drop(done);
    });
    // Only replay typed selections. Re-check the catalog and endpoint at each launch.
    let mut selected = json!({});
    for key in [
        "action",
        "name",
        "kind",
        "os",
        "case",
        "arch",
        "server",
        "boardType",
    ] {
        if let Some(value) = request.get(key) {
            selected[key] = value.clone();
        }
    }
    for _ in 0..100 {
        if let Ok(dir) = directory(ws, &id)
            && dir.join("run.json").exists()
        {
            let mut result = json!({"id":id,"uri":format!("tgos://workspace/{}/run/{id}",ws.id)});
            if agent.is_none()
                && let Err(e) = crate::workspace::save(dir.join("request.json"), &selected)
            {
                result["warning"] = json!(e.to_string());
            }
            return Ok(result);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anyhow::bail!("未收到启动记录，请在运行记录中确认状态")
}
