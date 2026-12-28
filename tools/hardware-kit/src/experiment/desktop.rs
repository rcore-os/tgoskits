//! A graphical experiment owns its kernel and a disposable overlay of the prepared disk.
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Workspace, lock, output, parse, read, xtask};
use crate::workspace::{load, now, save};

pub(super) const NAME: &str = "ubuntu-desktop";
pub(super) const TERMINAL: &str = "local-terminal";
const ALPINE: &str =
    "id=disk0,if=none,format=raw,file=${workspace}/target/axbuild/rootfs/rootfs-x86_64-alpine.img";
const APP: &str = "apps/starry/ubuntu-desktop";
const DISK: &str = "id=disk0,if=none,format=raw,file=${workspace}/target/ubuntu-desktop/rootfs.raw";

pub(super) fn graphical(meta: &Value) -> bool {
    meta["os"] == "starry"
        && meta["kind"] == "qemu"
        && matches!(meta["preset"].as_str(), Some(NAME | TERMINAL))
}

/// Derive the graphical console from the ordinary StarryOS kernel and disk.
pub(super) fn create_terminal(ws: &Workspace, dir: &Path) -> Result<()> {
    let path = dir.join("build.toml");
    output(
        xtask(ws)?
            .args(["starry", "defconfig", "qemu-x86_64", "--output"])
            .arg(&path),
    )?;
    let mut build = parse(&read(&path)?)?;
    let features = build["features"]
        .as_array_mut()
        .context("内核配置缺少 features")?;
    for f in [
        "local-terminal",
        "ax-driver/virtio-gpu",
        "ax-driver/virtio-input",
    ] {
        if !features.iter().any(|item| item == f) {
            features.push(json!(f));
        }
    }
    fs::write(path, toml::to_string_pretty(&build)?)?;
    let mut cfg = parse(&read(
        &ws.root.join("os/StarryOS/configs/qemu/qemu-x86_64.toml"),
    )?)?;
    let args = cfg["args"].as_array_mut().context("缺少 QEMU 参数")?;
    let index = args
        .iter()
        .position(|s| s == "-nographic")
        .context("预设显示参数已改变")?;
    args.remove(index);
    args.extend(
        [
            "-vnc",
            "none",
            "-serial",
            "stdio",
            "-vga",
            "none",
            "-device",
            "virtio-gpu-pci,xres=1024,yres=768",
            "-device",
            "virtio-keyboard-pci",
            // Studio forwards absolute pointer events even on text consoles.
            "-device",
            "virtio-tablet-pci",
        ]
        .map(Value::from),
    );
    // An explicit readiness check supports services without manual_desktop_v1.
    cfg["shell_check_steps"] = json!([{"shell_prefix":"root@starry:", "shell_cmd":"test -c /dev/tty1 && echo READY_LOCAL","success_regex":[r"(?m)^READY_LOCAL\s*$"]}]);
    fs::write(dir.join("qemu.toml"), toml::to_string_pretty(&cfg)?)?;
    fs::write(
        dir.join("experiment.toml"),
        toml::to_string(&json!({"os":"starry","preset":TERMINAL,"kind":"qemu"}))?,
    )?;
    Ok(())
}

fn terminal_disk(ws: &Workspace) -> Result<PathBuf> {
    crate::jobs::doctor()?;
    let report = output(xtask(ws)?.args(["starry", "rootfs", "--arch", "x86_64"]))?;
    let path = report
        .lines()
        .find_map(|line| line.strip_prefix("rootfs ready at "))
        .context("未找到准备好的 Alpine 根镜像")?;
    Path::new(path).canonicalize().map_err(Into::into)
}

pub(super) fn create(ws: &Workspace, dir: &Path) -> Result<()> {
    let app = ws.root.join(APP);
    fs::write(
        dir.join("build.toml"),
        read(&app.join("build-x86_64-unknown-none.toml"))?,
    )?;
    let mut cfg = parse(&read(&app.join("qemu-x86_64.toml"))?)?;
    let args = cfg["args"].as_array_mut().context("缺少 QEMU 参数")?;
    for pair in [["-display", "gtk"], ["-monitor", "none"]] {
        let i = args
            .windows(2)
            .position(|v| v == pair)
            .context("桌面模板显示参数已改变")?;
        args.drain(i..i + 2);
    }
    args.extend([json!("-vnc"), json!("none")]);
    fs::write(dir.join("qemu.toml"), toml::to_string_pretty(&cfg)?)?;
    fs::write(
        dir.join("experiment.toml"),
        toml::to_string(&json!({"os":"starry","preset":NAME,"kind":"qemu"}))?,
    )?;
    Ok(())
}

pub(super) fn execute(
    ws: &Workspace,
    snapshot: &Path,
    name: &str,
    build_only: bool,
    terminal: bool,
) -> Result<Value> {
    let target = ws.root.join("target/studio-desktop");
    let _guard = lock(&ws.home, "desktop.lock")?;
    let disk = if build_only {
        None
    } else if terminal {
        Some(terminal_disk(ws)?)
    } else {
        Some(preflight()?)
    };
    let build = snapshot.join("build.toml");
    ensure!(
        parse(&read(&build)?)?["target"] == "x86_64-unknown-none",
        "桌面需要 x86_64-unknown-none 内核"
    );
    let status = xtask(ws)?
        .env("CARGO_TARGET_DIR", &target)
        .env("AXBUILD_NO_SNAPSHOT", "1")
        .args(["starry", "build", "--config"])
        .arg(build)
        .status()?;
    ensure!(status.success(), "桌面内核构建失败");
    let Some(disk) = disk else {
        return Ok(json!({"name":name}));
    };
    let id = env::var_os("TG_EXECUTION_DIR")
        .and_then(|p| Path::new(&p).file_name()?.to_str()?.parse::<Uuid>().ok())
        .unwrap_or_else(Uuid::new_v4);
    let dir = ws.runs().join(id.to_string());
    fs::create_dir_all(ws.runs())?;
    fs::create_dir(&dir)?;
    let elf = dir.join("kernel.elf");
    fs::copy(target.join("x86_64-unknown-none/release/starryos"), &elf)?;
    let config = if terminal {
        let mut cfg = parse(&read(&snapshot.join("qemu.toml"))?)?;
        let args = cfg["args"].as_array_mut().context("缺少 QEMU 参数")?;
        let drive = args
            .iter_mut()
            .find(|s| **s == ALPINE)
            .context("请保留预设的 Alpine 系统盘")?;
        ensure!(!disk.to_string_lossy().contains(','), "镜像路径不能含逗号");
        *drive = json!(format!(
            "id=disk0,if=none,format=raw,snapshot=on,file={}",
            disk.display()
        ));
        cfg
    } else {
        prepare(snapshot, &dir, &disk)?
    };
    let git = |args: &[&str]| output(Command::new("git").current_dir(&ws.root).args(args));
    let project = json!({
        "workspace": ws.id,
        "started": now(),
        "profile": if terminal {TERMINAL}else{NAME},
        "run_id": id,
        "experiment": name,
        "commit": git(&["rev-parse","HEAD"])?.trim(),
        "dirty": !git(&["status","--porcelain"])?.is_empty()
    });
    save(dir.join("project.json"), &project)?;
    let launch = dir.join("project.launch.json");
    save(
        &launch,
        &json!({"version":1,"project":project,"config":config,"elf":elf}),
    )?;
    let status = crate::runtime::ostool()?
        .current_dir(&ws.root)
        .args(["studio", "--submit"])
        .arg(launch)
        .status()?;
    ensure!(status.success(), "提交桌面失败");
    let mut receipt = load(dir.join("project.launch.receipt.json"))?;
    receipt["run_id"] = json!(id);
    Ok(receipt)
}

fn preflight() -> Result<PathBuf> {
    let base = if let Some(path) = env::var_os("UBUNTU_DESKTOP_DIR") {
        PathBuf::from(path)
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
            .context("缺少缓存目录")?
            .join("tgoskits/ubuntu-desktop")
    };
    let disk = base.join("vm/rootfs.raw");
    ensure!(
        disk.is_file(),
        "请先运行 {APP}/prepare.sh install 准备 Ubuntu 系统盘"
    );
    let service = crate::jobs::doctor()?;
    ensure!(
        service["capabilities"]
            .as_array()
            .is_some_and(|v| v.iter().any(|c| c == "manual_desktop_v1")),
        "请升级支持 manual_desktop_v1 的 ostool 和本地设备服务"
    );
    disk.canonicalize().map_err(Into::into)
}

fn prepare(snapshot: &Path, dir: &Path, disk: &Path) -> Result<Value> {
    let mut cfg = parse(&read(&snapshot.join("qemu.toml"))?)?;
    let args = cfg["args"].as_array_mut().context("缺少 QEMU 参数")?;
    let overlay = dir.join("rootfs.img");
    let drive = args
        .iter_mut()
        .find(|s| **s == DISK)
        .context("请保留模板的 Ubuntu 系统盘参数")?;
    ensure!(
        !overlay.to_string_lossy().contains(','),
        "桌面运行路径不能含逗号"
    );
    *drive = json!(format!(
        "id=disk0,if=none,format=qcow2,file={}",
        overlay.display()
    ));
    if let Ok(node) = env::var("OSTOOL_RENDER_NODE") {
        let index = node
            .strip_prefix("/dev/dri/renderD")
            .context("渲染设备路径无效")?;
        ensure!(
            index.parse::<u32>().is_ok() && Path::new(&node).exists(),
            "渲染设备不可用"
        );
        args.extend([
            json!("-display"),
            json!(format!("egl-headless,gl=on,rendernode={node}")),
        ]);
    }
    ensure!(
        Command::new("qemu-img")
            .args(["create", "-f", "qcow2", "-F", "raw", "-b"])
            .arg(disk)
            .arg(overlay)
            .status()?
            .success(),
        "创建桌面写入层失败"
    );
    Ok(cfg)
}
