//! A run owns its Unix stream. A browser may detach without closing the guest.
use std::{
    collections::{HashMap, VecDeque},
    os::unix::fs::PermissionsExt,
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};

const HISTORY: usize = 256 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Client {
    pub socket: WebSocket,
    pub expires: tokio::time::Instant,
}

#[derive(Clone, Default)]
pub(crate) struct Consoles(Arc<Mutex<HashMap<String, mpsc::Sender<Client>>>>);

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
                    let (tx, rx) = mpsc::channel(1);
                    sessions.0.lock().await.insert(id.clone(), tx);
                    if let Err(error) = serve(stream, rx).await {
                        eprintln!("console {id}: {error}");
                    }
                    sessions.0.lock().await.remove(&id);
                }
                Err(error) => eprintln!("console {id}: {error}"),
            }
        });
        Ok(done)
    }

    pub async fn sender(&self, id: &str) -> Option<mpsc::Sender<Client>> {
        self.0.lock().await.get(id).cloned()
    }
}

async fn send(socket: &mut WebSocket, data: Vec<u8>) -> bool {
    matches!(
        timeout(WRITE_TIMEOUT, socket.send(Message::Binary(data.into()))).await,
        Ok(Ok(()))
    )
}

async fn serve(mut stream: UnixStream, mut clients: mpsc::Receiver<Client>) -> Result<()> {
    let mut history = VecDeque::with_capacity(HISTORY);
    let mut browser: Option<Client> = None;
    let mut buffer = [0; 8192];
    loop {
        tokio::select! {
            result = stream.read(&mut buffer) => {
                let n = result?;
                if n == 0 { return Ok(()); }
                let excess = (history.len() + n).saturating_sub(HISTORY);
                history.drain(..excess);
                history.extend(&buffer[..n]);
                if let Some(client) = &mut browser && !send(&mut client.socket, buffer[..n].to_vec()).await {
                    browser = None;
                }
            }
            Some(mut client) = clients.recv() => {
                if browser.is_some() {
                    let _ = timeout(WRITE_TIMEOUT, client.socket.send(Message::Text("busy".into()))).await;
                } else if send(&mut client.socket, history.iter().copied().collect()).await {
                    browser = Some(client);
                }
            }
            message = async {
                let Some(client) = &mut browser else {
                    return std::future::pending().await;
                };
                tokio::time::timeout_at(client.expires, client.socket.recv()).await.ok().flatten()
            } => {
                match message {
                    Some(Ok(Message::Binary(data))) => timeout(WRITE_TIMEOUT, stream.write_all(&data)).await??,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    _ => browser = None,
                }
            }
        }
    }
}
