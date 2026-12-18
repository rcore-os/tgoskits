use std::sync::{Arc, Mutex};

use anyhow::{Context, ensure};
use futures::{SinkExt, StreamExt};
use ostool_service::{jobs::Event, lifecycle};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use crate::sterm::TerminalInput;

pub(crate) async fn run(
    kind: &'static str,
    spec: impl serde::Serialize,
    inbound: mpsc::Sender<Vec<u8>>,
    mut outbound: mpsc::UnboundedReceiver<TerminalInput>,
    mut stop: oneshot::Receiver<()>,
    stderr: Arc<Mutex<Vec<u8>>>,
) -> anyhow::Result<Option<i32>> {
    let endpoint = lifecycle::connect(true).await?;
    let mut request = format!(
        "{}/api/v1/jobs/{kind}/ws",
        endpoint.url().replacen("http:", "ws:", 1)
    )
    .into_client_request()?;
    let mut auth = endpoint
        .authorization()
        .parse::<reqwest::header::HeaderValue>()?;
    auth.set_sensitive(true);
    request.headers_mut().insert("authorization", auth);
    let (mut ws, _) = connect_async(request).await?;
    ws.send(Message::Text(serde_json::to_string(&spec)?.into()))
        .await?;
    let mut pending: Option<TerminalInput> = None;
    let mut started = false;
    let mut stopping = false;
    let mut closed = false;
    loop {
        tokio::select! {
            _=&mut stop,if !stopping=>{
                stopping=true;
                ws.send(Message::Text("cancel".into())).await?;
            }
            input=outbound.recv(),if !closed && started && !stopping && pending.is_none()=>{
                if let Some(input)=input{
                    ws.send(Message::Binary(input.bytes().to_vec().into())).await?;
                    pending=Some(input);
                }else{closed=true}
            }
            message=ws.next()=>match message.context("{kind} service disconnected before exit")?? {
                Message::Text(text)=>match serde_json::from_str::<Event>(&text)? {
                    Event::Started{id}=>{started=true;log::info!("{kind} job {id}");}
                    Event::Notice{message}=>eprintln!("{message}"),
                    Event::Exit{code}=>return Ok(code),
                    Event::Flushed=>pending.take().context("unexpected {kind} write acknowledgement")?.acknowledge_flushed(),
                    Event::Failed{message}=>{
                        if let Some(input)=pending.take(){input.acknowledge_failed(&message)}
                        anyhow::bail!("{message}")
                    }
                },
                Message::Binary(frame)=>{
                    ensure!(matches!(frame.first(),Some(1|2)),"invalid {kind} stream");
                    if frame[0]==2{
                        let mut capture=stderr.lock().unwrap();
                        let limit=(256*1024usize).saturating_sub(capture.len());
                        capture.extend(frame[1..].iter().take(limit));
                    }

                    if let Err(mpsc::error::TrySendError::Full(_))=inbound.try_send(frame[1..].to_vec()){anyhow::bail!("terminal overflow: {kind} evidence incomplete")}
                }
                Message::Close(_)=>anyhow::bail!("{kind} attachment closed without status"),
                _=>{}
            }
        }
    }
}
