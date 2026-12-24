//! Typed entry points shared by the command line and the paired browser.
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{
    runs,
    workspace::{Workspace, lock},
};

#[derive(clap::Subcommand)]
pub enum Action {
    Templates {
        #[arg(long)]
        os: String,
    },
    List,
    Create {
        name: String,
        #[arg(long)]
        os: String,
        #[arg(long, required_unless_present = "app", conflicts_with = "app")]
        preset: Option<String>,
        #[arg(long, requires = "arch")]
        app: Option<String>,
        #[arg(long, requires = "app")]
        arch: Option<String>,
    },
    Clone {
        name: String,
        new: String,
    },
    Show {
        name: String,
    },
    Build {
        name: String,
    },
    Run {
        name: String,
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        board_type: Option<String>,
    },
    Boards {
        #[arg(long)]
        server: Option<String>,
    },
}

pub fn xtask(ws: &Workspace) -> Result<Command> {
    let mut cmd = crate::runtime::runner()?;
    cmd.current_dir(&ws.root);
    Ok(cmd)
}
fn output(cmd: &mut Command) -> Result<String> {
    let result = cmd.output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?)
}
fn query(ws: &Workspace, args: &[&str]) -> Result<Value> {
    Ok(serde_json::from_str(&output(
        xtask(ws)?.env("TG_CATALOG_JSON", "1").args(args),
    )?)?)
}
fn system(os: &str) -> Result<&str> {
    match os {
        "arceos" | "axvisor" => Ok(os),
        "starry" => Ok("StarryOS"),
        _ => bail!("未知系统"),
    }
}
fn templates(ws: &Workspace, os: &str) -> Result<Value> {
    system(os)?;
    query(ws, &[os, "config", "ls"])
}
fn catalog(ws: &Workspace, os: &str, kind: &str) -> Result<Value> {
    system(os)?;
    ensure!(matches!(kind, "board" | "qemu"), "类型无效");
    query(ws, &[os, "test", kind, "--list"])
}
fn folder(ws: &Workspace, name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "实验名请用字母、数字、下划线或连字符"
    );
    let root = ws.root.join(".tgos/experiments");
    fs::create_dir_all(&root)?;
    let path = root.join(name);
    ensure!(
        root.canonicalize()? == root && !path.is_symlink(),
        "不支持软链接"
    );
    Ok(path)
}
fn read(path: &Path) -> Result<String> {
    ensure!(
        path.canonicalize()? == path && path.metadata()?.len() <= 524288,
        "配置路径或大小无效"
    );
    Ok(fs::read_to_string(path)?)
}
fn parse(s: &str) -> Result<Value> {
    Ok(serde_json::to_value(toml::from_str::<toml::Table>(s)?)?)
}
fn info(dir: &Path) -> Result<Value> {
    let meta = parse(&read(&dir.join("experiment.toml"))?)?;
    system(meta["os"].as_str().unwrap_or_default())?;
    ensure!(
        matches!(meta["kind"].as_str(), Some("board" | "qemu")),
        "运行类型无效"
    );
    Ok(meta)
}
fn files(dir: &Path) -> Result<Vec<String>> {
    if info(dir)?.get("app").is_some() {
        return Ok(vec!["qemu".into()]);
    }
    let mut names = vec![
        "build".to_owned(),
        info(dir)?["kind"].as_str().unwrap().to_owned(),
    ];
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(n) = name.strip_suffix(".toml")
            && n.starts_with("guest-")
        {
            names.push(n.to_owned())
        }
    }
    Ok(names)
}
fn copy(dir: &Path, dest: &Path) -> Result<()> {
    for file in files(dir)?.into_iter().chain(["experiment".to_owned()]) {
        let file = format!("{file}.toml");
        fs::write(dest.join(&file), read(&dir.join(file))?)?;
    }
    Ok(())
}
fn list(ws: &Workspace) -> Result<Value> {
    let mut result = vec![];
    for entry in fs::read_dir(folder(ws, "_")?.parent().unwrap())?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(dir) = folder(ws, &name) {
            let mut row = info(&dir).unwrap_or_else(|e| json!({"error":e.to_string()}));
            row["name"] = json!(name);
            result.push(row)
        }
    }
    result.sort_by_key(|r| r["name"].to_string());
    Ok(json!(result))
}
fn create(ws: &Workspace, name: &str, init: impl FnOnce(&Path) -> Result<()>) -> Result<Value> {
    let dir = folder(ws, name)?;
    let tmp = tempfile::tempdir_in(dir.parent().unwrap())?;
    init(tmp.path())?;
    let _guard = lock(&ws.home, "experiment.lock")?;
    ensure!(!dir.exists(), "实验已存在");
    fs::rename(tmp.path(), &dir)?;
    Ok(json!({"name":name,"path":dir}))
}
fn applications(ws: &Workspace) -> Result<Value> {
    let list = output(xtask(ws)?.args(["starry", "app", "list", "--kind", "qemu"]))?;
    let mut choices = Vec::new();
    for line in list.lines() {
        let Some(name) = line
            .strip_prefix("qemu\t")
            .and_then(|s| s.split_whitespace().next())
        else {
            continue;
        };
        if !name.split('/').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && !p.starts_with('.')
        }) {
            continue;
        }
        let base = ws.root.join("apps/starry").join(name);
        for arch in ["x86_64", "aarch64", "riscv64", "loongarch64"] {
            if base.join(format!("qemu-{arch}.toml")).is_file() {
                choices.push(json!({"app":name,"arch":arch}));
            }
        }
    }
    Ok(json!(choices))
}

fn initialize(
    ws: &Workspace,
    dir: &Path,
    os: &str,
    preset: &str,
    app: &str,
    arch: &str,
) -> Result<()> {
    if app.is_empty() {
        return generate(ws, dir, os, preset);
    }
    ensure!(
        os == "starry"
            && preset.is_empty()
            && applications(ws)?
                .as_array()
                .is_some_and(|rows| rows.contains(&json!({"app":app,"arch":arch}))),
        "应用或架构不在目录中"
    );
    let path = ws
        .root
        .join("apps/starry")
        .join(app)
        .join(format!("qemu-{arch}.toml"));
    let raw = read(&path)?;
    parse(&raw)?;
    fs::write(dir.join("qemu.toml"), raw)?;
    fs::write(
        dir.join("experiment.toml"),
        toml::to_string(&json!({"os":os,"kind":"qemu","app":app,"arch":arch}))?,
    )?;
    Ok(())
}
fn generate(ws: &Workspace, dir: &Path, os: &str, preset: &str) -> Result<()> {
    let choices = templates(ws, os)?;
    let choice = choices
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == preset)
        .context("找不到模板")?;
    let base = ws.root.join("os").join(system(os)?).join("configs");
    let board = choice["board"].as_str().unwrap();
    let arch = choice["target"]
        .as_str()
        .unwrap()
        .split('-')
        .next()
        .unwrap()
        .trim_end_matches("gc");
    let kind = if board.starts_with("qemu-") {
        "qemu"
    } else {
        "board"
    };
    let mut build = parse(&output(
        xtask(ws)?.args([os, "config", "show", "--preset", preset]),
    )?)?;
    if let Some(vms) = build.get_mut("vm_configs").and_then(Value::as_array_mut) {
        let guest = base.join(format!("vms/qemu/{arch}/arceos-smp1.toml"));
        if vms.is_empty() && kind == "qemu" && guest.is_file() {
            vms.push(json!(guest))
        }
        for (index, vm) in vms.iter_mut().enumerate() {
            let path = ws.root.join(vm.as_str().context("无效 VM 配置")?);
            let file = format!("guest-{index}.toml");
            fs::write(dir.join(&file), read(&path)?)?;
            *vm = json!(file);
        }
    }
    fs::write(dir.join("build.toml"), toml::to_string_pretty(&build)?)?;
    let run = if kind == "qemu" {
        let mut path = base.join(format!("qemu/{preset}.toml"));
        if !path.exists() {
            path = base.join(format!("qemu/qemu-{arch}.toml"))
        }
        let mut cfg = parse(&read(&path)?)?;
        if let Some(args) = cfg["args"].as_array_mut()
            && !args.iter().any(|s| s == "-snapshot")
        {
            args.push(json!("-snapshot"))
        }
        toml::to_string_pretty(&cfg)?
    } else {
        let path = base.join(format!("board/{board}-board.toml"));
        if path.exists() {
            read(&path)?
        } else {
            let ty = match board {
                "orangepi-5-plus" => "OrangePi-5-Plus",
                "rock-4d" => "Rock-4D",
                _ => board,
            };
            toml::to_string(&json!({"board_type":ty,"timeout":300}))?
        }
    };
    fs::write(dir.join(format!("{kind}.toml")), run)?;
    fs::write(
        dir.join("experiment.toml"),
        toml::to_string(&json!({"os":os,"preset":preset,"kind":kind}))?,
    )?;
    Ok(())
}
fn endpoint(value: &str) -> Result<String> {
    if matches!(value, "local" | "local://service/") {
        return Ok("local://service/".into());
    }
    let url = reqwest::Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "请填写不含凭据的 HTTP(S) 服务地址"
    );
    Ok(url.to_string())
}
fn options(args: &mut Vec<String>, server: &str, ty: &str) -> Result<()> {
    if !server.is_empty() {
        let url = endpoint(server)?;
        // Explicit URLs must not inherit a different port from a project or user profile.
        let port = reqwest::Url::parse(&url)?.port_or_known_default();
        args.extend(["--server".into(), url]);
        if let Some(port) = port {
            args.extend(["--port".into(), port.to_string()]);
        }
    }
    if !ty.is_empty() {
        ensure!(!ty.starts_with('-') && ty.len() < 128, "板型无效");
        args.extend(["--board-type".into(), ty.into()]);
    }
    Ok(())
}
fn execute(ws: &Workspace, name: &str, build: bool, server: &str, ty: &str) -> Result<Value> {
    let dir = folder(ws, name)?;
    let meta = info(&dir)?;
    let mode = if build {
        "build"
    } else {
        meta["kind"].as_str().unwrap()
    };
    ensure!(
        mode == "board" || server.is_empty() && ty.is_empty(),
        "仅实体板可指定服务器或板型"
    );
    let tmp = tempfile::tempdir()?;
    let snapshot = env::var_os("TG_EXECUTION_DIR")
        .map(|d| PathBuf::from(d).join("config"))
        .unwrap_or_else(|| tmp.path().join("config"));
    fs::create_dir(&snapshot)?;
    {
        let _guard = lock(&ws.home, "experiment.lock")?;
        copy(&dir, &snapshot)?;
    }
    ensure!(info(&snapshot)? == meta, "实验已改变，请重新运行");
    let mut cmd = xtask(ws)?;
    if mode == "qemu"
        && env::var_os("OSTOOL_SERVICE_DIR").is_none()
        && let Some(run) = env::var_os("TG_EXECUTION_DIR")
    {
        cmd.env("OSTOOL_SERVICE_DIR", PathBuf::from(run).join("service"));
    }
    if let Some(app) = meta["app"].as_str() {
        ensure!(
            mode == "qemu" && meta["os"] == "starry",
            "应用需要通过 QEMU 运行"
        );
        let arch = meta["arch"].as_str().context("缺少应用架构")?;
        ensure!(
            applications(ws)?
                .as_array()
                .is_some_and(|rows| rows.contains(&json!({"app":app,"arch":arch}))),
            "应用或架构已改变"
        );
        let status = cmd
            .args([
                "starry",
                "app",
                "qemu",
                "-t",
                app,
                "--arch",
                arch,
                "--qemu-config",
            ])
            .arg(snapshot.join("qemu.toml"))
            .status()?;
        ensure!(status.success(), "应用运行失败");
        return Ok(json!({"name":name}));
    }
    let path = snapshot.join("build.toml");
    let mut config = parse(&read(&path)?)?;
    if let Some(vms) = config.get_mut("vm_configs").and_then(Value::as_array_mut) {
        for file in vms {
            let n = file.as_str().context("VM 配置无效")?;
            ensure!(
                files(&snapshot)?
                    .iter()
                    .any(|f| f.starts_with("guest-") && format!("{f}.toml") == n),
                "请使用实验目录中的 guest-*.toml"
            );
            *file = json!(snapshot.join(n));
        }
        fs::write(&path, toml::to_string_pretty(&config)?)?;
    }
    cmd.args([meta["os"].as_str().unwrap(), mode, "--config"])
        .arg(path);
    if !build {
        cmd.arg(format!("--{mode}-config"))
            .arg(snapshot.join(format!("{mode}.toml")));
    }
    let mut args = vec![];
    options(&mut args, server, ty)?;
    ensure!(cmd.args(args).status()?.success(), "运行失败");
    Ok(json!({"name":name}))
}
pub fn cli(ws: &Workspace, action: Action) -> Result<Value> {
    use Action::*;
    match action {
        Templates { os } => templates(ws, &os),
        List => list(ws),
        Create {
            name,
            os,
            preset,
            app,
            arch,
        } => create(ws, &name, |dir| {
            initialize(
                ws,
                dir,
                &os,
                &preset.unwrap_or_default(),
                &app.unwrap_or_default(),
                &arch.unwrap_or_default(),
            )
        }),
        Clone { name, new } => create(ws, &new, |dir| copy(&folder(ws, &name)?, dir)),
        Show { name } => {
            let dir = folder(ws, &name)?;
            let mut data = info(&dir)?;
            for f in files(&dir)? {
                data[&f] = parse(&read(&dir.join(format!("{f}.toml")))?)?;
            }
            Ok(data)
        }
        Build { name } => execute(ws, &name, true, "", ""),
        Run {
            name,
            server,
            board_type,
        } => execute(
            ws,
            &name,
            false,
            server.as_deref().unwrap_or_default(),
            board_type.as_deref().unwrap_or_default(),
        ),
        Boards { server } => boards(server.as_deref().unwrap_or_default()),
    }
}

fn ostool(args: &[&str]) -> Result<Value> {
    Ok(serde_json::from_str(&output(
        crate::runtime::ostool()?.args(args),
    )?)?)
}
fn boards(server: &str) -> Result<Value> {
    if server.is_empty() {
        return ostool(&["board", "types"]);
    }
    let mut args = vec![];
    options(&mut args, server, "")?;
    Ok(serde_json::from_str(&output(
        crate::runtime::ostool()?
            .args(["board", "types"])
            .args(args),
    )?)?)
}
fn register(id: &str, value: &Value) -> Result<Value> {
    let mut cmd = crate::runtime::ostool()?;
    cmd.args(["board", "local"]);
    if id.is_empty() {
        cmd.arg("--create");
    } else {
        cmd.args(["--update", id]);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    serde_json::to_writer(child.stdin.take().unwrap(), value)?;
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(serde_json::from_slice(&result.stdout)?)
}

fn sources(ws: &Workspace, os: &str) -> Result<Value> {
    fn visit(root: &Path, dir: &Path, os: &str, out: &mut Vec<Value>) -> Result<()> {
        if !dir.exists() || dir.is_symlink() {
            return Ok(());
        }
        for e in fs::read_dir(dir)? {
            let e = e?;
            let file = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            if e.file_type()?.is_dir() && !matches!(&*name, "target" | "node_modules" | ".git") {
                visit(root, &file, os, out)?;
            } else if e.file_type()?.is_file() && name.ends_with(".toml") {
                let prefix = name.trim_end_matches(".toml").split('-').next().unwrap();
                let schema = match prefix {
                    "build" => os,
                    "qemu" | "board" => prefix,
                    _ if name.ends_with("-board.toml") => "board",
                    _ => continue,
                };
                out.push(json!({"path":file.strip_prefix(root)?,"schema":schema}))
            }
        }
        Ok(())
    }
    let mut out = vec![];
    visit(
        &ws.root,
        &ws.root.join("os").join(system(os)?).join("configs"),
        os,
        &mut out,
    )?;
    visit(
        &ws.root,
        &ws.root.join("test-suit").join(system(os)?.to_lowercase()),
        os,
        &mut out,
    )?;
    out.sort_by_key(|v| v["path"].to_string());
    Ok(json!(out))
}

fn patch(table: &mut dyn toml_edit::TableLike, old: &Value, new: &Value) -> Result<()> {
    for key in old.as_object().context("配置必须是表")?.keys() {
        if new.get(key).is_none() {
            table.remove(key);
        }
    }
    for (k, v) in new.as_object().context("配置必须是表")? {
        if old.get(k) == Some(v) {
            continue;
        }
        if let Some(t) = table.get_mut(k).and_then(|i| i.as_table_like_mut())
            && v.is_object()
        {
            patch(t, &old[k], v)?;
        } else if v.is_null() {
            table.remove(k);
        } else {
            let mut doc = toml::to_string(&json!({k:v}))?.parse::<toml_edit::DocumentMut>()?;
            let mut item = doc.remove(k).context("无法写入字段")?;
            if let Some(before) = table.get(k).and_then(|i| i.as_value())
                && let Some(after) = item.as_value_mut()
            {
                *after.decor_mut() = before.decor().clone();
            }
            table.insert(k, item);
        }
    }
    Ok(())
}
fn edit(ws: &Workspace, r: &Value) -> Result<Value> {
    let get = |k: &str| r[k].as_str().unwrap_or_default();
    let os = get("os");
    let (path, schema) = if !get("path").is_empty() {
        let all = sources(ws, os)?;
        let found = all
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == r["path"])
            .context("未登记的项目配置")?;
        (
            ws.root.join(get("path")),
            found["schema"].as_str().unwrap().to_owned(),
        )
    } else {
        let dir = folder(ws, get("name"))?;
        let file = get("file");
        ensure!(files(&dir)?.iter().any(|n| n == file), "没有该配置文件");
        let meta = info(&dir)?;
        (
            dir.join(format!("{file}.toml")),
            if file == "build" {
                meta["os"].as_str().unwrap().to_owned()
            } else {
                file.to_owned()
            },
        )
    };
    let _guard = lock(&ws.home, "experiment.lock")?;
    let mut raw = read(&path)?;
    if get("action") == "save" {
        ensure!(raw == get("original"), "文件已被修改，请重新打开后合并");
        let text = get("text");
        parse(text)?;
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        tmp.as_file()
            .set_permissions(path.metadata()?.permissions())?;
        tmp.write_all(text.as_bytes())?;
        if !get("saveAs").is_empty() {
            let name = get("saveAs");
            ensure!(
                name.ends_with(".toml")
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')),
                "需要 TOML 文件名"
            );
            tmp.persist_noclobber(path.with_file_name(name))?;
            return Ok(json!({"saved":name}));
        }
        tmp.persist(&path)?;
        raw = text.into();
    }
    if get("action") == "preview" {
        let mut doc = get("text").parse::<toml_edit::DocumentMut>()?;
        patch(doc.as_table_mut(), &parse(get("text"))?, &r["data"])?;
        return Ok(json!({"text":doc.to_string()}));
    }
    let schema = if schema.starts_with("guest-") {
        Value::Null
    } else {
        query(ws, &["config-schema", &schema])?
    };
    Ok(json!({"text":raw,"data":parse(&raw)?,"schema":schema}))
}

fn launch_test(ws: &Workspace, r: &Value) -> Result<Value> {
    let os = r["os"].as_str().context("请选择系统")?;
    let kind = r["kind"].as_str().context("请选择类型")?;
    let case = &r["case"];
    ensure!(
        catalog(ws, os, kind)?.as_array().unwrap().contains(case),
        "用例已变更，请刷新"
    );
    let mut args = vec![os.into(), "test".into(), kind.into()];
    if (os == "arceos" && kind == "qemu") || (os == "axvisor" && case["group"] != ".") {
        args.extend(["-g".into(), case["group"].as_str().unwrap().into()]);
    }
    if kind == "board" {
        args.extend(["--board".into(), case["board"].as_str().unwrap().into()]);
        options(
            &mut args,
            r["server"].as_str().unwrap_or_default(),
            r["boardType"].as_str().unwrap_or_default(),
        )?;
    } else {
        ensure!(
            case["archs"].as_array().unwrap().contains(&r["arch"]),
            "架构不匹配"
        );
        args.extend(["--arch".into(), r["arch"].as_str().unwrap().into()]);
    }
    args.extend([
        "-c".into(),
        case["name"]
            .as_str()
            .unwrap()
            .split(" (")
            .next()
            .unwrap()
            .into(),
    ]);
    runs::launch(ws, &args, r, None)
}
pub fn request(ws: &Workspace, consoles: &crate::console::Consoles, r: Value) -> Result<Value> {
    let get = |k: &str| r[k].as_str().unwrap_or_default();
    let name = get("name");
    let os = get("os");
    let id = get("id");
    match get("action") {
        "templates" => templates(ws, os),
        "parse" => Ok(json!({"data":parse(get("text"))?})),
        "catalog" => catalog(ws, os, get("kind")),
        "test" => launch_test(ws, &r),
        "sources" => sources(ws, os),
        "list" => list(ws),
        "applications" => applications(ws),
        "create" => create(ws, name, |dir| {
            initialize(ws, dir, os, get("preset"), get("app"), get("arch"))
        }),
        "clone" => create(ws, get("new"), |dir| copy(&folder(ws, name)?, dir)),
        "files" => Ok(json!(files(&folder(ws, name)?)?)),
        "edit" | "save" | "preview" => edit(ws, &r),
        "build" | "run" => {
            let meta = info(&folder(ws, name)?)?;
            let mut args = vec!["experiment".into(), get("action").into(), name.into()];
            if meta["kind"] == "board" && get("action") == "run" {
                if !get("server").is_empty() {
                    args.extend(["--server".into(), endpoint(get("server"))?]);
                }
                options(&mut args, "", get("boardType"))?;
            }
            let shell = meta["kind"] == "qemu" && get("action") == "run" && meta["app"].is_null();
            runs::launch(ws, &args, &r, shell.then_some(consoles))
        }
        "boards" => boards(get("server")),
        "local" => ostool(&["board", "local"]),
        "schema" => ostool(&["board", "schema"]),
        "register" => register(id, &r["data"]),
        "scan" => ostool(&["device", "scan"]),
        "repeat" => {
            let saved = runs::repeat(ws, id)?;
            ensure!(
                matches!(saved["action"].as_str(), Some("run" | "build" | "test")),
                "无效记录"
            );
            request(ws, consoles, saved)
        }
        "runs" => runs::list(ws),
        "log" => runs::details(ws, id, r["offset"].as_u64()),
        "cancel" => runs::cancel(ws, id),
        _ => bail!("未知操作"),
    }
}
