//! Read execution records independently of the process that started the run.
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    process::Stdio,
};

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    experiment::xtask,
    workspace::{Workspace, load},
};

fn directory(ws: &Workspace, id: &str) -> Result<PathBuf> {
    let dir = ws
        .root
        .join(".tgos/runs")
        .join(Uuid::parse_str(id)?.to_string());
    ensure!(dir.canonicalize()? == dir, "无效记录目录");
    Ok(dir)
}

fn summary(ws: &Workspace, id: &str) -> Result<Value> {
    let dir = directory(ws, id)?;
    let mut run = load(dir.join("run.json"))?;
    ensure!(run["id"] == id, "无效记录");
    if run["ended"].is_null() {
        let stat = fs::read_to_string(format!("/proc/{}/stat", run["pid"].as_u64().unwrap_or(0)))
            .unwrap_or_default();
        let ticks = stat
            .rsplit_once(')')
            .and_then(|(_, s)| s.split_whitespace().nth(19));
        run["active"] = json!(ticks.is_some() && ticks == run["start"].as_str());
    }
    run["uri"] = json!(format!("tgos://workspace/{}/run/{id}", ws.id));
    Ok(run)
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
    rows.truncate(100);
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
        run["active"] == true && run["source"] == "gui",
        "只能停止网页启动的运行"
    );
    fs::File::create_new(directory(ws, id)?.join("cancel"))?;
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
    let id = Uuid::new_v4().to_string();
    let mut command = xtask(ws)?;
    command.env_remove("AXBUILD_QEMU_SOCKET");
    let done = consoles
        .map(|hub| hub.prepare(id.clone(), &mut command))
        .transpose()?;
    let mut child = command
        .args(args)
        .env("TG_RUN_SOURCE", "gui")
        .env("TG_RUN_ID", &id)
        .env_remove("TG_EXECUTION_DIR")
        .env_remove("TG_TASK_REF")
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
            crate::workspace::save(dir.join("request.json"), &selected)?;
            return Ok(json!({"id":id}));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anyhow::bail!("未收到启动记录，请在运行记录中确认状态")
}
