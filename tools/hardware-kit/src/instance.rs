//! Serialize publication and ticket rotation across checkouts. Only the child
//! binds the socket. It exits on EOF unless the parent acknowledges publication.
use std::{
    fs,
    io::{self, BufRead, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    num::NonZeroU16,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use rusqlite::{Connection, OpenFlags};
use rustix::process::{self, Pid, PidfdFlags, Signal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    server,
    workspace::{Workspace, load, lock, now, registry, save},
};

#[derive(Args)]
pub(crate) struct Options {
    #[arg(value_enum, default_value = "start")]
    action: Action,
    #[arg(long, conflicts_with = "listen")]
    port: Option<NonZeroU16>,
    #[arg(long,value_parser=address)]
    listen: Option<u16>,
    #[arg(long,value_parser=address)]
    browser: Option<u16>,
    #[arg(long, value_enum)]
    shell: Option<crate::connection::Shell>,
    #[arg(long)]
    ssh: Option<String>,
    #[arg(long, hide = true)]
    workspace: Option<Uuid>,
}

#[derive(ValueEnum, Clone, Copy, PartialEq)]
enum Action {
    Start,
    Prepare,
    Upgrade,
    Rollback,
    Doctor,
    Connect,
    #[value(hide = true)]
    Ticket,
    List,
    Status,
    Stop,
    Restart,
}

pub(crate) fn address(value: &str) -> Result<u16> {
    let addr: SocketAddrV4 = value.parse()?;
    ensure!(
        addr.ip() == &Ipv4Addr::LOCALHOST && addr.port() != 0,
        "仅支持 127.0.0.1:PORT"
    );
    Ok(addr.port())
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Instance {
    pub id: Uuid,
    root: PathBuf,
    pub name: String,
    port: u16,
    pub browser: u16,
    pub mapped: bool,
    since: f64,
    pid: u32,
    start: String,
}

fn start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    Some(fields.nth(18)?.to_owned())
}

impl Instance {
    fn live(&self) -> bool {
        start_time(self.pid).as_ref() == Some(&self.start)
    }

    fn stop(&self) -> Result<()> {
        let pid = Pid::from_raw(self.pid.try_into()?).context("无效进程")?;
        let fd = process::pidfd_open(pid, PidfdFlags::empty())?;
        if self.live() {
            process::pidfd_send_signal(fd, Signal::TERM)?;
        }
        for _ in 0..100 {
            if !self.live() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("等待 Studio 关闭超时")
    }

    fn describe(&self) -> Result<Value> {
        let mut result = json!(self);
        let db = self.root.join(".tgos/studio/studio.db");
        if db.is_file() {
            let db = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let (plans, running): (i64, i64) = db.query_row(
                "SELECT (SELECT count(distinct id) FROM plans),(SELECT count(*) FROM progress \
                 WHERE status='running')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            result["plans"] = json!(plans);
            result["running"] = json!(running);
        }
        Ok(result)
    }
}

pub(crate) fn instances() -> Result<Vec<Instance>> {
    let mut active = Vec::new();
    for file in fs::read_dir(registry()?)? {
        let path = file?.path();
        if path.extension().is_some_and(|e| e == "json") {
            let instance: Instance = serde_json::from_value(load(path)?)?;
            if instance.live() {
                active.push(instance);
            }
        }
    }
    Ok(active)
}

fn bind(port: Option<u16>, previous: Option<u16>) -> Result<TcpListener> {
    let listen = |p| TcpListener::bind((Ipv4Addr::LOCALHOST, p));
    if let Some(port) = port {
        return listen(port).with_context(|| format!("端口 {port} 不可用"));
    }
    for candidate in previous.into_iter().chain(7840..8840) {
        match listen(candidate) {
            Ok(socket) => return Ok(socket),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("可用端口不足，请指定 --port")
}

fn launch(ws: &Workspace, port: Option<u16>, browser: Option<u16>) -> Result<Instance> {
    ensure!(
        server::has_assets(),
        "请先在 tools/hardware-kit/web 执行 npm ci 和 npm run build，再运行 cargo xtask studio"
    );
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("serve").current_dir(&ws.root);
    if let Some(p) = port {
        cmd.arg("--port").arg(p.to_string());
    }
    if let Some(p) = browser {
        cmd.arg("--browser").arg(format!("127.0.0.1:{p}"));
    }
    let log = ws.home.join("studio.log");
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::options().append(true).create(true).open(&log)?)
        .spawn()?;
    let mut publish = || -> Result<Instance> {
        let mut line = String::new();
        io::BufReader::new(child.stdout.take().context("缺少启动通道")?).read_line(&mut line)?;
        ensure!(!line.is_empty(), "启动失败，检查 {}", log.display());
        let instance: Instance = serde_json::from_str(&line)?;
        ensure!(
            instance.pid == child.id() && instance.id == ws.id,
            "工作区启动状态不一致"
        );
        save(ws.home.join("port"), &instance.port)?;
        save(registry()?.join(format!("{}.json", ws.id)), &instance)?;
        child
            .stdin
            .take()
            .context("缺少确认通道")?
            .write_all(b"ok\n")?;
        Ok(instance)
    };
    let result = publish();
    if result.is_err() {
        let _ = child.kill();
        child.wait()?;
    }
    result
}

pub(crate) fn token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub(crate) fn manage(options: Options) -> Result<Value> {
    match options.action {
        Action::Doctor => return crate::runtime::doctor(),
        Action::Prepare | Action::Upgrade | Action::Rollback => {
            return crate::runtime::prepare(
                options
                    .action
                    .to_possible_value()
                    .context("无效操作")?
                    .get_name(),
            );
        }
        _ => {}
    }
    let ws = &Workspace::open()?;
    if let Some(id) = options.workspace {
        ensure!(id == ws.id, "工作区已改变");
    }
    let dir = registry()?;
    let _guard = lock(&dir, "instances.lock")?;
    fs::write(
        dir.join(format!("{}.path", ws.id)),
        ws.root.as_os_str().as_encoded_bytes(),
    )?;
    let active = instances()?;
    let action = options.action;
    if action == Action::List {
        return Ok(Value::Array(
            active
                .iter()
                .map(Instance::describe)
                .collect::<Result<_>>()?,
        ));
    }
    let port = options.listen.or(options.port.map(NonZeroU16::get));
    let mut browser = options.browser;
    let mut running = active.into_iter().find(|i| i.id == ws.id);
    if let Some(old) = &running {
        if matches!(action, Action::Stop | Action::Restart) {
            old.stop()?;
            if old.mapped {
                browser.get_or_insert(old.browser);
            }
            running = None;
        } else {
            ensure!(old.root == ws.root, "工作区已移动，请使用 studio restart");
            ensure!(
                port.is_none_or(|p| p == old.port)
                    && (action == Action::Ticket || browser.is_none_or(|p| p == old.browser)),
                "工作区已启动，如需修改端口请使用 restart"
            );
        }
    }
    if action == Action::Stop {
        return Ok(json!({"stopped": true}));
    }
    if action == Action::Status {
        return running.map_or_else(|| Ok(json!({"running": false})), |i| i.describe());
    }
    let instance = match running {
        Some(i) => i,
        None => launch(ws, port, browser)?,
    };
    if action == Action::Connect {
        return crate::connection::connect(
            &ws.root,
            ws.id,
            instance.port,
            options
                .shell
                .context("请指定 --shell bash、zsh 或 powershell")?,
            options.ssh.as_deref(),
        );
    }
    let browser = browser.unwrap_or(instance.browser);
    let ticket = mint(ws.id, browser)?;
    let url = format!("http://127.0.0.1:{browser}/");
    if action == Action::Ticket {
        return Ok(json!({"pair_url":format!("{url}#pair={ticket}")}));
    }
    let mut result = json!(instance);
    result["ticket"] = json!(ticket);
    result["url"] = json!(url);
    Ok(result)
}

pub(crate) fn mint(id: Uuid, port: u16) -> Result<String> {
    let dir = registry()?.join(id.to_string());
    let _guard = lock(&dir, "tickets.lock")?;
    let mut count = 0;
    for file in fs::read_dir(&dir)? {
        let path = file?.path();
        if path.extension().is_some_and(|ext| ext == "ticket") {
            if load(&path)?["expires"].as_f64().is_none_or(|t| t <= now()) {
                fs::remove_file(path)?;
            } else {
                count += 1;
            }
        }
    }
    ensure!(count < 64, "待使用的配对链接过多，请稍后重试");
    let ticket = token();
    let path = dir.join(format!("{ticket}.ticket"));
    save(path, &json!({"port":port,"expires":now()+120.0}))?;
    Ok(ticket)
}

pub(crate) fn consume(id: Uuid, port: u16, ticket: &str) -> Result<bool> {
    if ticket.len() != 64 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(false);
    }
    let dir = registry()?.join(id.to_string());
    let _guard = lock(&dir, "tickets.lock")?;
    let path = dir.join(format!("{ticket}.ticket"));
    if !path.is_file() {
        return Ok(false);
    }
    let data = load(&path)?;
    if data["port"] != port || data["expires"].as_f64().is_none_or(|t| t <= now()) {
        return Ok(false);
    }
    fs::remove_file(path)?;
    Ok(true)
}

pub(crate) fn serve(ws: Workspace, options: Options) -> Result<()> {
    process::setsid()?;
    let pref = ws.home.join("port");
    let previous = if pref.try_exists()? {
        Some(
            fs::read_to_string(pref)?
                .trim()
                .parse::<NonZeroU16>()?
                .get(),
        )
    } else {
        None
    };
    let listener = bind(options.port.map(NonZeroU16::get), previous)?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let pid = std::process::id();
    ws.write(|_| Ok(()))?;
    let instance = Instance {
        id: ws.id,
        root: ws.root.clone(),
        name: ws
            .root
            .file_name()
            .context("缺少项目名")?
            .to_string_lossy()
            .into_owned(),
        port,
        browser: options.browser.unwrap_or(port),
        mapped: options.browser.is_some(),
        since: now(),
        pid,
        start: start_time(pid).context("无法读取启动时间")?,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let app = runtime.block_on(async { server::router(ws, &instance) })?;
    println!("{}", serde_json::to_string(&instance)?);
    io::stdout().flush()?;
    let mut ack = String::new();
    io::stdin().read_line(&mut ack)?;
    ensure!(ack == "ok\n", "启动未确认");
    runtime.block_on(async {
        use axum::serve::ListenerExt;
        let listener = tokio::net::TcpListener::from_std(listener)?.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
        axum::serve(listener, app).await
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_collision_fails_automatic_port_falls_back() -> Result<()> {
        let first = bind(Some(0), None)?;
        let busy = first.local_addr()?.port();
        assert!(bind(Some(busy), None).is_err());
        let next = bind(None, Some(busy))?;
        assert_ne!(next.local_addr()?.port(), busy);
        Ok(())
    }
}
