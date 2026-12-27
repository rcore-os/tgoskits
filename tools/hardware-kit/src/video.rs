//! Bind an explicitly selected capture source to one run. The browser only
//! sees the latest frame and cannot open paths or initiate capture.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{runs, workspace::Workspace};

const LIMIT: u64 = 8 * 1024 * 1024;

pub(crate) fn publish(ws: &Workspace, id: Uuid, source: PathBuf) -> Result<Value> {
    let id = id.to_string();
    let dir = runs::directory(ws, &id)?;
    ensure!(runs::summary(ws, &id)?["active"] == true, "运行已结束");
    let guard = fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("video.lock"))?;
    guard.try_lock().context("已有采集源")?;
    let mut input = Command::new("ffmpeg");
    input.args(["-nostdin", "-loglevel", "error"]);
    if source == Path::new("-") {
        input.args(["-f", "mjpeg", "-i", "pipe:0"]);
    } else {
        let path = source.canonicalize()?;
        let index = path
            .to_str()
            .and_then(|p| p.strip_prefix("/dev/video"))
            .context("需要 V4L2 视频采集设备")?;
        index.parse::<u32>()?;
        input.args(["-f", "v4l2", "-i"]).arg(path);
    }
    let temp = tempfile::tempdir_in(&dir)?;
    let image = temp.path().join("latest.jpg");
    let mut child = input
        .args([
            "-vf",
            "fps=8",
            "-q:v",
            "4",
            "-f",
            "image2",
            "-update",
            "1",
            "-atomic_writing",
            "1",
        ])
        .arg(&image)
        .stdout(Stdio::null())
        .spawn()?;
    let frame = dir.join("display.jpg");
    let result = (|| -> Result<Value> {
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "视频采集失败");
                break;
            }
            if runs::summary(ws, &id)?["active"] != true {
                break;
            }
            if image.is_file() {
                ensure!(image.metadata()?.len() <= LIMIT, "画面过大");
                fs::rename(&image, &frame)?;
            }
            std::thread::sleep(Duration::from_millis(90));
        }
        Ok(json!({"run":id}))
    })();
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_file(frame);
    result
}

pub(crate) fn available(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join("display.jpg")).is_ok_and(|m| {
        m.is_file()
            && m.len() <= LIMIT
            && m.modified().is_ok_and(|t| {
                SystemTime::now().duration_since(t).unwrap_or_default() < Duration::from_secs(3)
            })
    })
}

pub(crate) fn frame(ws: &Workspace, id: Uuid) -> Result<Vec<u8>> {
    let dir = runs::directory(ws, &id.to_string())?;
    ensure!(available(&dir), "视频源已断开");
    let mut bytes = Vec::new();
    fs::File::open(dir.join("display.jpg"))?
        .take(LIMIT)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.starts_with(&[0xff, 0xd8]), "无效画面");
    Ok(bytes)
}
