//! Independent input verification for the 1024x768 Qt guest.
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Job, doctor, logged, output};
use crate::workspace::{Workspace, load, now, save};

pub(super) fn baseline(dir: &Path) -> Result<Value> {
    let mut result = json!({});
    let mut chunk = vec![0; 1024 * 1024];
    for name in ["kernel.elf", "rootfs.img", "project.launch.json"] {
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut file = File::open(dir.join(name))?;
        loop {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            hash.update(&chunk[..n]);
        }
        result[name] = json!(hex::encode(hash.finish()));
    }
    Ok(result)
}

impl Job {
    fn wait_for(&self, seconds: u64, ready: impl Fn(&Value) -> Result<bool>) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            let status = self.status()?;
            ensure!(
                status["intervened"] == false && status["job"]["phase"] == "running",
                "复测被干预或已退出 {}",
                self.0
            );
            if ready(&status)? {
                return Ok(status);
            }
            sleep(Duration::from_millis(400));
        }
        bail!("复测超时 {}", self.0)
    }
    fn exercise(&self, dir: &Path) -> Result<Vec<String>> {
        let screen = self.wait_for(300, |s| {
            Ok(s["ready"] == true && s["size"] == json!([1024, 768]))
        })?;
        let token = self.input(json!({"type":"claim"}))?["token"].take();
        ensure!(token.is_string(), "未取得输入权");
        // Give Weston time to focus the newly entered surface before clicking.
        for x in [150, 170, 854] {
            self.input(json!({"type":"pointer","token":token,"generation":screen["generation"],"x":x,"y":326,"button":null,"down":false}))?;
            sleep(Duration::from_millis(550));
            if x == 150 {
                continue;
            }
            for down in [true, false] {
                self.input(json!({"type":"pointer","token":token,"generation":screen["generation"],"x":x,"y":326,"button":"left","down":down}))?;
                sleep(Duration::from_millis(180));
            }
        }
        for key in ["8", "ret"] {
            for down in [true, false] {
                self.input(json!({"type":"key","token":token,"key":key,"down":down}))?;
                sleep(Duration::from_millis(180));
            }
        }
        self.input(json!({"type":"release","token":token}))?;
        self.wait_for(15, |_| {
            Ok(output(&mut self.command("log"))?.contains("QT_RESULT 7 * 8 = 56"))
        })?;
        let log = output(&mut self.command("log"))?;
        let events: Vec<_> = log
            .lines()
            .filter_map(|line| {
                line.split_once("QT_INPUT ")
                    .map(|(_, s)| s.trim().to_owned())
            })
            .collect();
        ensure!(
            events == ["mouse 7", "mouse ×", "keyboard 8", "keyboard ="],
            "客体输入序列不匹配 {events:?}"
        );
        sleep(Duration::from_secs(1));
        self.frame(dir)?;
        fs::write(dir.join("uart.log"), log)?;
        self.wait_for(3, |_| Ok(true))?;
        Ok(events)
    }
    fn cleanup(&self) -> Result<Value> {
        output(&mut self.command("cancel"))?;
        let terminal: Value = serde_json::from_str(&output(
            self.command("wait").args(["--until", "exit", "--json"]),
        )?)?;
        ensure!(
            terminal["intervened"] == false
                && terminal["job"]["cleanup_error"].is_null()
                && terminal["job"]["phase"] == "canceled",
            "不能确认复测清理 {}",
            self.0
        );
        Ok(terminal["job"].clone())
    }
}

pub(crate) fn replay(ws: &Workspace, parent_id: Uuid) -> Result<Value> {
    doctor()?;
    let parent = ws.runs().join(parent_id.to_string());
    let saved = load(parent.join("baseline.json"))?;
    ensure!(
        baseline(&parent)? == saved,
        "构建输入已改变，拒绝复用历史证据"
    );
    let mut launch = load(parent.join("project.launch.json"))?;
    let project = &mut launch["project"];
    ensure!(
        project["workspace"] == ws.id.to_string() && project["run_id"] == parent_id.to_string(),
        "旧工作区运行需要重新构建"
    );
    let id = Uuid::new_v4();
    let dir = ws.runs().join(id.to_string());
    fs::create_dir(&dir)?;
    project["run_id"] = json!(id);
    project["replay_of"] = json!(parent_id);
    project["started"] = json!(now());
    save(dir.join("project.json"), project)?;
    let request = dir.join("project.launch.json");
    save(&request, &launch)?;
    logged(
        Command::new("ostool")
            .args(["studio", "--submit"])
            .arg(request),
        &dir,
    )?;
    let mut receipt = load(dir.join("project.launch.receipt.json"))?;
    let job = Job::from_receipt(&receipt)?;
    let result = job.exercise(&dir);
    let cleanup = job
        .cleanup()
        .with_context(|| format!("清理作业 {}", job.0))?;
    receipt["events"] = json!(result?);
    receipt["cleanup"] = cleanup;
    receipt["run_id"] = json!(id);
    receipt["baseline"] = saved;
    receipt["guest_result"] = json!(56);
    receipt["intervened"] = json!(false);
    save(dir.join("replay.json"), &receipt)?;
    Ok(receipt)
}
