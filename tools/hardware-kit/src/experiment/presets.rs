//! Materialize an isolated experiment from the system's own preset and runtime template.
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{BOARD_ASSET_DIR, Workspace, desktop, output, parse, query, read, system, xtask};

#[derive(Deserialize)]
struct Preset {
    name: String,
    board: String,
    target: String,
}

impl Preset {
    fn arch(&self) -> &str {
        self.target
            .split('-')
            .next()
            .unwrap_or_default()
            .trim_end_matches("gc")
    }

    fn kind(&self) -> &'static str {
        if self.board.starts_with("qemu-") {
            "qemu"
        } else {
            "board"
        }
    }
}

pub(super) fn templates(ws: &Workspace, os: &str) -> Result<Value> {
    let mut presets = catalog(ws, os)?;
    if os == "starry"
        && ws
            .root
            .join("apps/starry/ubuntu-desktop/qemu-x86_64.toml")
            .is_file()
    {
        presets.push(Preset {
            name: desktop::NAME.into(),
            board: "qemu-x86_64".into(),
            target: "x86_64-unknown-none".into(),
        });
    }
    if os == "starry" && presets.iter().any(|p| p.name == "qemu-x86_64") {
        presets.push(Preset {
            name: desktop::TERMINAL.into(),
            board: "qemu-x86_64".into(),
            target: "x86_64-unknown-none".into(),
        });
    }
    let preferred = (os == "starry").then(|| preferred_qemu(&presets)).flatten();
    Ok(Value::Array(
        presets
            .iter()
            .map(|p| {
                json!({
                    "name":p.name, "board":p.board, "target":p.target, "kind":p.kind(),
                    "recommended":preferred == Some(p.name.as_str())
                })
            })
            .collect(),
    ))
}

pub(super) fn generate(ws: &Workspace, dir: &Path, os: &str, name: &str) -> Result<()> {
    if os == "starry" && name == desktop::NAME {
        return desktop::create(ws, dir);
    }
    if os == "starry" && name == desktop::TERMINAL {
        return desktop::create_terminal(ws, dir);
    }
    let preset = catalog(ws, os)?
        .into_iter()
        .find(|p| p.name == name)
        .context("找不到模板")?;
    let base = ws.root.join(BOARD_ASSET_DIR).join(&preset.board).join(os);
    let kind = preset.kind();
    let shell = os == "starry" && kind == "qemu";
    let build = dir.join("build.toml");
    if shell {
        output(
            xtask(ws)?
                .args(["starry", "defconfig", name, "--output"])
                .arg(&build),
        )?;
    } else {
        write_build(ws, dir, &base, os, &preset)?;
    }
    let runtime = if kind == "qemu" {
        qemu_template(&ws.root, &base, os, &preset)?
    } else {
        board_template(&base, &preset.board)?
    };
    fs::write(dir.join(format!("{kind}.toml")), runtime)?;
    fs::write(
        dir.join("experiment.toml"),
        toml::to_string(&json!({"os":os,"preset":name,"kind":kind}))?,
    )?;
    Ok(())
}

fn catalog(ws: &Workspace, os: &str) -> Result<Vec<Preset>> {
    system(os)?;
    Ok(serde_json::from_value(query(ws, &[os, "config", "ls"])?)?)
}

// Recommend only a standard system preset backed by an installed emulator.
fn preferred_qemu(presets: &[Preset]) -> Option<&str> {
    let path = env::var_os("PATH")?;
    presets
        .iter()
        .filter(|p| {
            let arch = p.arch();
            if p.name != format!("qemu-{arch}") || p.kind() != "qemu" {
                return false;
            }
            let emulator = format!("qemu-system-{arch}");
            env::split_paths(&path).any(|dir| {
                dir.join(&emulator)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        })
        .min_by_key(|p| p.arch() != env::consts::ARCH)
        .map(|p| p.name.as_str())
}

fn write_build(ws: &Workspace, dir: &Path, base: &Path, os: &str, preset: &Preset) -> Result<()> {
    let mut build = parse(&output(xtask(ws)?.args([
        os,
        "config",
        "show",
        "--preset",
        &preset.name,
    ]))?)?;
    if let Some(vms) = build.get_mut("vm_configs").and_then(Value::as_array_mut) {
        let guest = base.join("guests/arceos-smp1.toml");
        if vms.is_empty() && preset.kind() == "qemu" && guest.is_file() {
            vms.push(json!(guest))
        }
        for (index, vm) in vms.iter_mut().enumerate() {
            let path = ws.root.join(vm.as_str().context("无效 VM 配置")?);
            let file = format!("guest-{index}.toml");
            fs::write(dir.join(&file), read(&path)?)?;
            *vm = json!(file);
        }
    }
    Ok(fs::write(
        dir.join("build.toml"),
        toml::to_string_pretty(&build)?,
    )?)
}

fn qemu_template(root: &Path, base: &Path, os: &str, preset: &Preset) -> Result<String> {
    let filename = format!("{}.toml", preset.name);
    let path = [
        base.join(&filename),
        root.join("tests/system")
            .join(os)
            .join("profiles")
            .join(filename),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .unwrap_or_else(|| base.join(format!("qemu-{}.toml", preset.arch())));
    let mut cfg: toml::Table = toml::from_str(&read(&path)?)?;
    if os == "starry" {
        // ostool requires this field even when no serial output should end the session.
        cfg.insert("fail_regex".into(), toml::Value::Array(Vec::new()));
        for key in ["shell_check_steps", "success_regex", "timeout"] {
            cfg.remove(key);
        }
    }
    if let Some(args) = cfg.get_mut("args").and_then(toml::Value::as_array_mut)
        && !args.iter().any(|s| s.as_str() == Some("-snapshot"))
    {
        args.push("-snapshot".into());
    }
    Ok(toml::to_string_pretty(&cfg)?)
}

fn board_template(base: &Path, board: &str) -> Result<String> {
    let path = base.join(format!("{board}-board.toml"));
    if path.exists() {
        return read(&path);
    }
    let ty = match board {
        "orangepi-5-plus" => "OrangePi-5-Plus",
        "rock-4d" => "Rock-4D",
        _ => board,
    };
    Ok(toml::to_string(&json!({"board_type":ty,"timeout":300}))?)
}
