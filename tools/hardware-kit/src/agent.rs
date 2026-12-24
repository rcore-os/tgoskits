//! Local execution control stays off the browser API. Only the owner of the
//! private Unix socket can submit xtask arguments or write to a guest.
use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::{
    Attachment, Node, NodeCommand,
    console::Consoles,
    runs, store,
    workspace::{self, Workspace},
};

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    Uart {
        run: Uuid,
        socket: std::path::PathBuf,
    },
    Execute {
        plan: Option<String>,
        node: Option<String>,
        args: Vec<String>,
    },
    Input {
        run: Uuid,
        text: String,
    },
    Release {
        run: Uuid,
    },
}

pub(crate) fn call(request: Request) -> Result<Value> {
    let ws = Workspace::open()?;
    let path = workspace::load(ws.home.join("control.json"))?;
    let mut socket = UnixStream::connect(path.as_str().context("请先启动 Studio")?)
        .context("无法连接 Studio")?;
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    serde_json::to_writer(&socket, &(ws.id, request))?;
    socket.flush()?;
    socket.shutdown(Shutdown::Write)?;
    let mut data = Vec::new();
    socket.read_to_end(&mut data)?;
    let result: Value = serde_json::from_slice(&data)?;
    if let Some(error) = result["error"].as_str() {
        anyhow::bail!("{error}")
    }
    Ok(result)
}

pub(crate) fn listen(ws: Workspace, consoles: Consoles) -> Result<()> {
    let dir = tempfile::Builder::new()
        .prefix("tg-control-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()?;
    let path = dir.path().join("agent");
    let listener = tokio::net::UnixListener::bind(&path)?;
    workspace::save(ws.home.join("control.json"), &path)?;
    tokio::spawn(async move {
        let _dir = dir;
        while let Ok((mut stream, _)) = listener.accept().await {
            let ws = ws.clone();
            let hub = consoles.clone();
            tokio::spawn(async move {
                let reply = handle(&mut stream, ws, hub)
                    .await
                    .unwrap_or_else(|e| json!({"error":format!("{e:#}")}));
                let _ = stream.write_all(reply.to_string().as_bytes()).await;
            });
        }
    });
    Ok(())
}

async fn handle(
    stream: &mut tokio::net::UnixStream,
    ws: Workspace,
    hub: Consoles,
) -> Result<Value> {
    let mut buf = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        stream.take(65536).read_to_end(&mut buf),
    )
    .await??;
    let (id, request): (Uuid, Request) = serde_json::from_slice(&buf)?;
    ensure!(
        id == ws.id && workspace::load(ws.home.join("workspace.json"))?["id"] == id.to_string(),
        "工作区已改变"
    );
    match request {
        Request::Execute { plan, node, args } => {
            tokio::task::spawn_blocking(move || execute(&ws, &hub, plan.zip(node), args)).await?
        }
        Request::Uart { run, socket } => hub.attach(ws, run, socket).await,
        Request::Input { run, text } => hub.input(run, Some(text)).await,
        Request::Release { run } => hub.input(run, None).await,
    }
}

fn execute(
    ws: &Workspace,
    hub: &Consoles,
    target: Option<(String, String)>,
    args: Vec<String>,
) -> Result<Value> {
    let reference = target
        .as_ref()
        .map(|(p, n)| format!("tgos://workspace/{}/plan/{p}/node/{n}", ws.id));
    if let Some(reference) = &reference {
        let context = ws.read(|db| store::context(db, ws, reference))?;
        ensure!(
            context["selected"]
                .as_array()
                .is_some_and(|s| !s.is_empty()),
            "当前计划缺少该节点"
        );
    }
    let request = match args.as_slice() {
        [group, action, name, ..]
            if group == "experiment" && matches!(action.as_str(), "run" | "build") =>
        {
            json!({"action":action,"name":name})
        }
        _ => Value::Null,
    };
    let shell = request["action"] == "run" || args.get(1).is_some_and(|a| a == "qemu");
    let mut result = runs::start(
        ws,
        &args,
        &request,
        shell.then_some(hub),
        Some(reference.as_deref().unwrap_or_default()),
    )?;
    if let Some((plan, node)) = target {
        let id = result["id"].as_str().context("缺少运行 ID")?.parse()?;
        let source = Attachment {
            run: Some(id),
            file: None,
        };
        if let Err(e) = store::change(
            ws,
            NodeCommand::Attach {
                target: Node { plan, node },
                source,
            },
        ) {
            result["attachment_error"] = json!(e.to_string());
        }
    }
    Ok(result)
}
