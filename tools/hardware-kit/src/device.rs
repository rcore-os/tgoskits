//! The paired browser never sees the per-actor ostool credential.
use std::{
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use axum::{
    Extension,
    body::Bytes,
    extract::{Path, State},
    http::{Method, StatusCode as Code, header},
    response::{IntoResponse, Response},
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
    instance::address,
    server::{Actor, App},
};

#[derive(Clone)]
pub(crate) struct Session {
    url: String,
    key: String,
}

struct Endpoint {
    port: u16,
    retry: Instant,
}

pub(crate) struct Devices {
    workspace: Uuid,
    client: Client,
    endpoint: Mutex<Endpoint>,
}

#[derive(Deserialize)]
struct Pairing {
    url: String,
    ticket: String,
}

impl Devices {
    pub fn new(workspace: Uuid) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()?;
        Ok(Self {
            workspace,
            client,
            endpoint: Mutex::new(Endpoint {
                port: 0,
                retry: Instant::now(),
            }),
        })
    }

    async fn connect(&self) -> Result<Session> {
        // Serialize ticket creation and consumption, never ordinary frame/input traffic.
        let mut endpoint = self.endpoint.lock().await;
        ensure!(Instant::now() >= endpoint.retry, "设备服务重试等待中");
        endpoint.retry = Instant::now() + Duration::from_secs(8);
        let mut command = tokio::process::Command::from(crate::runtime::ostool()?);
        command
            .args([
                "studio",
                "--listen",
                &format!("127.0.0.1:{}", endpoint.port),
                "--workspace",
                &self.workspace.to_string(),
                "--json",
            ])
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(12), command.output()).await??;
        endpoint.port = 0;
        ensure!(output.status.success(), "ostool studio 启动失败");
        let pairing: Pairing = serde_json::from_slice(&output.stdout)?;
        let port = address(
            pairing
                .url
                .trim_end_matches('/')
                .trim_start_matches("http://"),
        )?;
        let url = format!("http://127.0.0.1:{port}");
        let response = self
            .client
            .post(format!("{url}/pair"))
            .header(header::ORIGIN, &url)
            .json(&pairing.ticket)
            .send()
            .await?;
        ensure!(response.status().is_success(), "ostool 配对失败");
        let key = response.json().await?;
        endpoint.port = port;
        endpoint.retry = Instant::now();
        Ok(Session { url, key })
    }

    async fn request(
        &self,
        actor: Actor,
        method: Method,
        path: String,
        body: Bytes,
    ) -> Result<Response, Code> {
        let device = {
            let mut slot = actor.session.lock().await;
            if slot.is_none() {
                *slot = Some(
                    self.connect()
                        .await
                        .map_err(|_| Code::SERVICE_UNAVAILABLE)?,
                );
            }
            slot.clone().ok_or(Code::SERVICE_UNAVAILABLE)?
        };
        let response = self
            .client
            .request(method, format!("{}{path}", device.url))
            .bearer_auth(&device.key)
            .header(header::ORIGIN, &device.url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await;
        let Some(resp) = response.ok().filter(|r| r.status() != Code::UNAUTHORIZED) else {
            let mut slot = actor.session.lock().await;
            if slot.as_ref().is_some_and(|s| s.key == device.key) {
                *slot = None;
            }
            return Err(Code::SERVICE_UNAVAILABLE);
        };
        let status = resp.status();
        let mime = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| header::HeaderValue::from_static("application/octet-stream"));
        let bytes = resp.bytes().await.map_err(|_| Code::BAD_GATEWAY)?;
        if path == "/jobs" && status == Code::OK {
            let data: Value = serde_json::from_slice(&bytes).map_err(|_| Code::BAD_GATEWAY)?;
            if data["workspace"] != self.workspace.to_string() {
                return Err(Code::FORBIDDEN);
            }
        }
        Ok((status, [(header::CONTENT_TYPE, mime)], bytes).into_response())
    }
}

pub(crate) async fn list(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Actor>,
) -> Result<Response, Code> {
    app.devices
        .request(actor, Method::GET, "/jobs".into(), Bytes::new())
        .await
}

pub(crate) async fn proxy(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Actor>,
    Path((id, action)): Path<(Uuid, String)>,
    method: Method,
    body: Bytes,
) -> Result<Response, Code> {
    match (&method, action.as_str()) {
        (&Method::GET, "frame" | "uart") | (&Method::POST, "input" | "cancel") => {}
        _ => return Err(Code::NOT_FOUND),
    }
    app.devices
        .request(actor, method, format!("/jobs/{id}/{action}"), body)
        .await
}
