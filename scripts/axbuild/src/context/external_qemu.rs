//! Submit an external kernel without registering a second boot image.
use std::{io::Write, path::Path};

use anyhow::{Context, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use ostool_service::{QemuSpec, jobs::Event, lifecycle};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use super::QemuConfig;

pub(super) async fn run(root: &Path, arch: &str, config: QemuConfig) -> anyhow::Result<()> {
    ensure!(!config.uefi, "external kernel requires direct QEMU boot");
    ensure!(
        config.args.iter().filter(|arg| *arg == "-kernel").count() == 1,
        "expected exactly one external kernel"
    );
    let spec = QemuSpec {
        arch: arch.to_owned(),
        cwd: root.canonicalize()?,
        workspace: root.to_owned(),
        args: config.args,
        shell_check_steps: config.shell_check_steps,
        fail_regex: config.fail_regex,
        timeout_secs: config.timeout,
    };
    let endpoint = lifecycle::connect(true).await?;
    let mut request = format!(
        "{}/api/v1/jobs/qemu/ws",
        endpoint.url().replacen("http:", "ws:", 1)
    )
    .into_client_request()?;
    let mut auth = endpoint
        .authorization()
        .parse::<reqwest::header::HeaderValue>()?;
    auth.set_sensitive(true);
    request.headers_mut().insert("authorization", auth);
    let (mut socket, _) = connect_async(request).await?;
    socket
        .send(Message::Text(serde_json::to_string(&spec)?.into()))
        .await?;
    while let Some(frame) = socket.next().await {
        match frame? {
            Message::Text(text) => match serde_json::from_str::<Event>(&text)? {
                Event::Started { id } => log::info!("QEMU job {id}"),
                Event::Notice { message } => eprintln!("{message}"),
                Event::Failed { message } => bail!("{message}"),
                Event::Exit { code: Some(0) } => return Ok(()),
                Event::Exit { code } => bail!("QEMU exited with status {code:?}"),
                Event::Flushed => bail!("unexpected QEMU input acknowledgement"),
            },
            Message::Binary(bytes) => {
                let (stream, data) = bytes.split_first().context("empty QEMU frame")?;
                match stream {
                    1 => {
                        let mut out = std::io::stdout().lock();
                        out.write_all(data)?;
                        out.flush()?;
                    }
                    2 => std::io::stderr().write_all(data)?,
                    _ => bail!("invalid QEMU stream {stream}"),
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    bail!("QEMU service disconnected before reporting exit status")
}
