//! A run owns its Unix stream. A browser may detach without closing the guest.
use std::{
    collections::{HashMap, VecDeque},
    os::unix::fs::PermissionsExt,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::extract::ws::{Message, WebSocket};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};
use uuid::Uuid;

const HISTORY: usize = 256 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Client {
    pub socket: WebSocket,
    pub expires: tokio::time::Instant,
}

#[derive(Clone, Default)]
pub(crate) struct Consoles(Arc<Mutex<HashMap<String, Sender>>>);

impl Consoles {
    /// Called by the blocking launcher. Keep the private directory until accept or child exit.
    pub fn prepare(
        &self,
        id: String,
        cmd: &mut std::process::Command,
    ) -> Result<oneshot::Sender<()>> {
        let dir = tempfile::Builder::new()
            .prefix("tg-console-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let path = dir.path().join("uart");
        let listener = UnixListener::bind(&path)?;
        cmd.env("AXBUILD_QEMU_SOCKET", path);
        let (done, mut exited) = oneshot::channel();
        let sessions = self.clone();
        tokio::spawn(async move {
            let accepted = tokio::select! {
                result = listener.accept() => result,
                _ = &mut exited => return,
            };
            drop(listener);
            drop(dir);
            match accepted {
                Ok((stream, _)) => {
                    let (tx, rx) = mpsc::channel(64);
                    sessions.0.lock().await.insert(id.clone(), tx.clone());
                    if let Err(error) = serve(stream, rx, tx).await {
                        eprintln!("console {id}: {error}");
                    }
                    sessions.0.lock().await.remove(&id);
                }
                Err(error) => eprintln!("console {id}: {error}"),
            }
        });
        Ok(done)
    }

    pub async fn attach(
        &self,
        ws: crate::workspace::Workspace,
        run: Uuid,
        path: std::path::PathBuf,
    ) -> Result<Value> {
        let id = run.to_string();
        let active = crate::runs::summary(&ws, &id)?;
        ensure!(
            active["active"] == true && active["workspace"] == ws.id.to_string(),
            "需要本工作区的活跃运行"
        );
        let dir = crate::runs::directory(&ws, &id)?;
        ensure!(
            active["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "board"))
                || dir.join("config/board.toml").is_file(),
            "只可连接实体板会话"
        );
        let (tx, rx) = mpsc::channel(64);
        let sessions = self.clone();
        {
            let mut rooms = self.0.lock().await;
            ensure!(!rooms.contains_key(&id), "已有串口会话");
            rooms.insert(id.clone(), tx.clone());
        }
        let stream = match timeout(WRITE_TIMEOUT, UnixStream::connect(path)).await {
            Ok(Ok(stream)) => stream,
            result => {
                self.0.lock().await.remove(&id);
                return Err(anyhow::anyhow!("串口连接失败: {result:?}"));
            }
        };
        tokio::spawn(async move {
            let ended = async {
                while crate::runs::summary(&ws, &id).is_ok_and(|r| r["active"] == true) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            };
            tokio::select! {
                _ = ended => {},
                result = serve(stream, rx, tx) => if let Err(e) = result {
                    eprintln!("board console {id}: {e}");
                },
            }
            sessions.0.lock().await.remove(&id);
        });
        Ok(json!({"run":run}))
    }

    pub async fn sender(&self, id: &str) -> Option<Sender> {
        self.0.lock().await.get(id).cloned()
    }

    pub async fn input(&self, run: Uuid, text: Option<String>) -> Result<Value> {
        let tx = self
            .sender(&run.to_string())
            .await
            .context("串口尚未连接或由自动测试独占")?;
        let (reply, rx) = oneshot::channel();
        tx.send(Event::Agent(text, reply))
            .await
            .map_err(|_| anyhow::anyhow!("串口已断开"))?;
        Ok(json!({"accepted":rx.await??}))
    }
}

pub(crate) type Sender = mpsc::Sender<Event>;
pub(crate) enum Event {
    Join(Box<Client>),
    Guest(Uuid, Message),
    Leave(Uuid),
    Agent(Option<String>, oneshot::Sender<Result<bool>>),
}

#[derive(Default)]
struct Room {
    peers: HashMap<Uuid, mpsc::Sender<Message>>,
    owner: Option<Uuid>,
    // Manual intervention suspends automated input until an explicit handback.
    suspended: bool,
    renewed: Option<tokio::time::Instant>,
    history: VecDeque<u8>,
}

async fn serve(
    mut stream: UnixStream,
    mut events: mpsc::Receiver<Event>,
    tx: Sender,
) -> Result<()> {
    let mut room = Room::default();
    let mut buffer = [0; 8192];
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            result = stream.read(&mut buffer) => {
                let n = result?;
                if n == 0 {return Ok(())}
                room.publish(&buffer[..n]);
            }
            _ = tick.tick() => room.expire(),
            Some(event) = events.recv() => room.handle(event, &tx, &mut stream).await?,
        }
    }
}

impl Room {
    fn expire(&mut self) {
        if self
            .renewed
            .is_some_and(|t| t.elapsed() > Duration::from_secs(6))
        {
            self.hand_off(None, false);
        }
    }

    async fn handle(&mut self, event: Event, tx: &Sender, stream: &mut UnixStream) -> Result<()> {
        self.expire();
        match event {
            Event::Join(client) => self.join(*client, tx.clone()),
            Event::Leave(id) => self.leave(id),
            Event::Guest(id, msg) => {
                if let Some(data) = self.browser(id, msg) {
                    timeout(WRITE_TIMEOUT, stream.write_all(&data)).await??;
                }
            }
            Event::Agent(text, reply) => {
                if self.suspended || self.owner.is_some_and(|id| !id.is_nil()) {
                    let _ = reply.send(Err(anyhow::anyhow!("人工控制尚未交还")));
                    return Ok(());
                }
                if let Some(text) = text {
                    self.hand_off(Some(Uuid::nil()), false);
                    timeout(WRITE_TIMEOUT, stream.write_all(text.as_bytes())).await??;
                } else {
                    self.hand_off(None, true)
                }
                let _ = reply.send(Ok(true));
            }
        }
        Ok(())
    }

    fn join(&mut self, client: Client, tx: Sender) {
        let (out, rx) = mpsc::channel(64);
        let id = Uuid::new_v4();
        let _ = out.try_send(Message::Binary(
            self.history.iter().copied().collect::<Vec<_>>().into(),
        ));
        self.peers.insert(id, out);
        self.notify();
        tokio::spawn(async move {
            let _ =
                tokio::time::timeout_at(client.expires, relay(client.socket, id, rx, &tx)).await;
            let _ = tx.send(Event::Leave(id)).await;
        });
    }

    fn leave(&mut self, id: Uuid) {
        self.peers.remove(&id);
        if self.owner == Some(id) {
            self.hand_off(None, false)
        }
    }

    fn publish(&mut self, data: &[u8]) {
        let excess = (self.history.len() + data.len()).saturating_sub(HISTORY);
        self.history.drain(..excess);
        self.history.extend(data);
        let msg = Message::Binary(data.to_vec().into());
        self.peers
            .retain(|_, out| out.try_send(msg.clone()).is_ok());
        if self
            .owner
            .is_some_and(|id| !id.is_nil() && !self.peers.contains_key(&id))
        {
            self.hand_off(None, false)
        }
    }

    fn browser(&mut self, id: Uuid, msg: Message) -> Option<axum::body::Bytes> {
        if !self.peers.contains_key(&id) {
            return None;
        }
        match msg {
            Message::Text(t)
                if t == "claim" && self.owner.is_none_or(|owner| owner.is_nil() || owner == id) =>
            {
                self.hand_off(Some(id), false)
            }
            Message::Text(t) if t == "heartbeat" && self.owner == Some(id) => {
                self.renewed = Some(tokio::time::Instant::now())
            }
            Message::Text(t) if t == "release" && self.owner == Some(id) => {
                self.hand_off(None, true)
            }
            Message::Text(t) if t == "blur" && self.owner == Some(id) => self.hand_off(None, false),
            Message::Binary(data) if self.owner == Some(id) => return Some(data),
            _ => {}
        }
        None
    }

    fn hand_off(&mut self, owner: Option<Uuid>, resume: bool) {
        self.owner = owner;
        if resume {
            self.suspended = false
        }
        self.renewed = owner.filter(|id| !id.is_nil()).map(|_| {
            self.suspended = true;
            tokio::time::Instant::now()
        });
        self.notify();
    }

    fn notify(&mut self) {
        self.peers.retain(|id, out| {
            let status = match self.owner {
                Some(owner) if owner == *id => "control",
                Some(owner) if owner.is_nil() => "agent",
                Some(_) => "busy",
                None if self.suspended => "paused",
                None => "watch",
            };
            out.try_send(Message::Text(status.into())).is_ok()
        });
    }
}

async fn relay(
    mut socket: WebSocket,
    id: Uuid,
    mut rx: mpsc::Receiver<Message>,
    tx: &Sender,
) -> Result<()> {
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Some(data) => timeout(WRITE_TIMEOUT, socket.send(data)).await??,
                None => return Ok(()),
            },
            msg = socket.recv() => match msg {
                Some(Ok(data @ (Message::Text(_) | Message::Binary(_)))) => {
                    tx.send(Event::Guest(id, data)).await.map_err(|_| anyhow::anyhow!("串口已关闭"))?;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                _ => return Ok(()),
            }
        }
    }
}
