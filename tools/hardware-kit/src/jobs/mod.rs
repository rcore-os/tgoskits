//! Only the fixed interactive profile can launch a guest. Plan text is data.
mod replay;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
pub(crate) use replay::replay;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    plan::Plan,
    workspace::{Workspace, load, now, save},
};

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| cmd.get_program().to_string_lossy().to_string())?;
    ensure!(
        out.status.success(),
        "{:?} 退出 {}",
        cmd.get_program(),
        out.status
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn logged(cmd: &mut Command, dir: &Path) -> Result<()> {
    let path = dir.join("build.log");
    let log = File::create(&path)?;
    let status = cmd.stdout(log.try_clone()?).stderr(log).status()?;
    ensure!(status.success(), "提交失败，查看 {}", path.display());
    Ok(())
}

fn xtask(ws: &Workspace) -> Result<Command> {
    let mut cmd = crate::runtime::runner()?;
    cmd.current_dir(&ws.root);
    Ok(cmd)
}

pub(crate) fn doctor() -> Result<Value> {
    output(Command::new("qemu-system-x86_64").arg("--version"))?;
    let mut service: Value = serde_json::from_str(
        &output(crate::runtime::ostool()?.args(["studio", "--doctor"]))
            .context("请检查配套 ostool CLI 和设备服务")?,
    )?;
    let caps = service["capabilities"].as_array().context("缺少服务能力")?;
    for required in [
        "managed_interactive_v1",
        "uart_attach_v1",
        "display_v1",
        "input_owner_v1",
    ] {
        ensure!(
            caps.iter().any(|v| v == required),
            "服务缺少能力 {required}"
        );
    }
    service["version"] = json!(output(crate::runtime::ostool()?.arg("--version"))?);
    Ok(service)
}

fn children(path: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = fs::read_dir(path)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

pub(crate) fn inspect(ws: &Workspace, preset: &str) -> Result<Value> {
    let list = output(xtask(ws)?.args(["starry", "config", "ls"]))?;
    let Some(target) = list
        .lines()
        .find(|row| row.split_whitespace().next() == Some(preset))
        .and_then(|row| row.split_whitespace().last())
    else {
        return Ok(
            json!({"preset": preset, "status": "blocked", "missing": ["preset","toolchain","boot evidence"]}),
        );
    };
    let mut catalog = json!({"preset": preset, "target": target, "status": "configured"});
    let mut tests = Vec::new();
    let base = ws.root.join("test-suit/starryos/board").join(preset);
    if base.is_dir() {
        for dir in children(&base)?.into_iter().filter(|d| d.is_dir()) {
            let name = dir.file_name().context("无效测试目录")?.to_string_lossy();
            let files = children(&dir)?;
            let configs = |prefix: &str| -> Result<Vec<PathBuf>> {
                files
                    .iter()
                    .filter(|f| {
                        f.file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with(prefix))
                            && f.extension().is_some_and(|e| e == "toml")
                    })
                    .map(|p| Ok(p.strip_prefix(&ws.root)?.to_owned()))
                    .collect()
            };
            let builds = configs("build-")?;
            for config in configs("board-")? {
                tests.push(json!({
                    "selector": format!("board-{preset}/{name}"),
                    "config": config,
                    "builds": builds
                }));
                if name == "uvc-v4l2" {
                    for build in &builds {
                        if fs::read_to_string(ws.root.join(build))?.contains("starry-kernel/uvc") {
                            catalog["uvc"] = json!({
                                "route": "R0",
                                "feature": "starry-kernel/uvc",
                                "evidence": config,
                                "device_verified": false
                            });
                        }
                    }
                }
            }
        }
    }
    catalog["tests"] = json!(tests);
    if preset == "qemu-x86_64" {
        let config = fs::read_to_string(ws.root.join("apps/starry/qt-calc/interactive.toml"))?;
        catalog["devices"] = json!(
            ["virtio-gpu-pci", "virtio-tablet-pci", "virtio-keyboard-pci"]
                .into_iter()
                .filter(|n| config.contains(n))
                .collect::<Vec<_>>()
        );
    }
    Ok(catalog)
}

fn check_history(ws: &Workspace, plan: &Plan) -> Result<()> {
    let current = serde_json::to_value(plan)?;
    if ws.runs().is_dir() {
        for dir in children(&ws.runs())? {
            let file = dir.join("project.json");
            if !file.is_file() {
                continue;
            }
            let prior = if dir.join("plan.json").is_file() {
                load(dir.join("plan.json"))?
            } else {
                load(file)?["plan"].take()
            };
            if prior["plan_id"] == plan.plan_id && prior != current {
                ensure!(
                    prior["revision"].as_i64().context("无效历史版本")? < plan.revision,
                    "修改计划后须增加 revision"
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn run(ws: &Workspace, path: &Path, profile: &str) -> Result<Value> {
    let bytes = fs::read(path)?;
    let plan = Plan::load(&bytes)?;
    let blocked = &plan.blocked;
    ensure!(
        blocked.is_empty() && plan.target.kind == "qemu" && plan.target.preset == "qemu-x86_64",
        "此计划不能启动图形 profile，阻塞步骤 {blocked:?}"
    );
    let service = doctor()?;
    ensure!(
        inspect(ws, "qemu-x86_64")?["devices"]
            .as_array()
            .is_some_and(|d| d.len() == 3),
        "缺少图形或输入设备"
    );
    check_history(ws, &plan)?;
    let id = Uuid::new_v4();
    let dir = ws.runs().join(id.to_string());
    fs::create_dir_all(&dir)?;
    let git = |args: &[&str]| output(Command::new("git").current_dir(&ws.root).args(args));
    let project = json!({
        "workspace": ws.id,
        "started": now(),
        "profile": profile,
        "run_id": id,
        "commit": git(&["rev-parse","HEAD"])?,
        "dirty": !git(&["status","--porcelain"])?.is_empty()
    });
    let request = dir.join("project.json");
    fs::write(dir.join("plan.json"), bytes)?;
    save(&request, &project)?;
    logged(
        xtask(ws)?
            .args([
                "starry",
                "app",
                "qemu",
                "-t",
                "qt-calc",
                "--arch",
                "x86_64",
                "--qemu-config",
                "interactive.toml",
                "--studio-request",
            ])
            .arg(request),
        &dir,
    )?;
    let mut receipt = load(dir.join("project.launch.receipt.json"))?;
    ensure!(
        receipt["instance"] == service["instance"] || receipt["instance"] == doctor()?["instance"],
        "服务实例发生变化，请核对 {}",
        dir.display()
    );
    receipt["run_id"] = json!(id);
    receipt["directory"] = json!(dir);
    Ok(receipt)
}

// Keep the device observer separate from any browser input lease.
pub(crate) async fn observe(ws: Workspace) {
    let mut known = std::collections::HashSet::new();
    loop {
        if let Ok(mut dirs) = tokio::fs::read_dir(ws.runs()).await {
            while let Ok(Some(dir)) = dirs.next_entry().await {
                let file = dir.path().join("project.launch.receipt.json");
                if known.contains(&file) || !file.is_file() {
                    continue;
                }
                let Ok(project) = load(dir.path().join("project.json")) else {
                    continue;
                };
                if project["workspace"] != ws.id.to_string() {
                    continue;
                }
                let Ok(job) = load(&file).and_then(|v| Job::from_receipt(&v)) else {
                    continue;
                };
                known.insert(file);
                tokio::spawn(async move {
                    loop {
                        let Ok(cmd) = job.command("inspect") else {
                            break;
                        };
                        let mut cmd = tokio::process::Command::from(cmd);
                        let output = tokio::time::timeout(
                            std::time::Duration::from_secs(8),
                            cmd.kill_on_drop(true).output(),
                        )
                        .await;
                        let Ok(Ok(out)) = output else { break };
                        let Ok(state) = serde_json::from_slice::<Value>(&out.stdout) else {
                            break;
                        };
                        if state["project"]["workspace"] != project["workspace"]
                            || state["project"]["run_id"] != project["run_id"]
                            || !matches!(state["job"]["phase"].as_str(), Some("running" | "queued"))
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(45)).await;
                    }
                });
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

struct Job(Uuid);
impl Job {
    fn from_receipt(receipt: &Value) -> Result<Self> {
        Ok(Self(serde_json::from_value(receipt["job_id"].clone())?))
    }

    fn command(&self, action: &str) -> Result<Command> {
        let mut cmd = crate::runtime::ostool()?;
        cmd.args([
            "job",
            "--server",
            "local://service/",
            action,
            &self.0.to_string(),
        ]);
        Ok(cmd)
    }

    fn status(&self) -> Result<Value> {
        Ok(serde_json::from_str(&output(
            &mut self.command("inspect")?,
        )?)?)
    }

    fn frame(&self, dir: &Path) -> Result<()> {
        output(
            self.command("frame")?
                .arg("--output")
                .arg(dir.join("frame.png")),
        )?;
        Ok(())
    }

    fn input(&self, event: Value) -> Result<Value> {
        let mut child = self
            .command("input")?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let write = child
            .stdin
            .take()
            .context("缺少输入通道")?
            .write_all(event.to_string().as_bytes());
        let reply = child.wait_with_output()?;
        write?;
        ensure!(reply.status.success(), "输入提交失败");
        Ok(serde_json::from_slice(&reply.stdout)?)
    }
}

pub(crate) fn report(ws: &Workspace, id: Uuid) -> Result<Value> {
    let dir = ws.runs().join(id.to_string());
    let receipt = load(dir.join("project.launch.receipt.json"))?;
    ensure!(
        doctor()?["instance"] == receipt["instance"],
        "服务已重启，不能关联旧作业"
    );
    let job = Job::from_receipt(&receipt)?;
    let status = job.status()?;
    ensure!(
        status["project"]["run_id"] == id.to_string()
            && status["project"]["workspace"] == ws.id.to_string(),
        "作业与运行不匹配"
    );
    if status["sequence"].as_u64().is_some_and(|n| n > 0) {
        job.frame(&dir)?;
    }
    save(dir.join("report.json"), &status)?;
    Ok(status)
}
