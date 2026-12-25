//! Same-origin, read-only plan API. Device commands use separate actor sessions.
use std::{collections::HashMap, convert::Infallible, process::Command, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{Method, StatusCode as Code, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use rust_embed::RustEmbed;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{
    Format,
    device::{Devices, Session},
    instance::{Instance, instances, token},
    report, store,
    workspace::{Workspace, load, now},
};

#[derive(Clone)]
pub(crate) struct Actor {
    pub(crate) expires: f64,
    port: u16,
    pub session: Arc<Mutex<Option<Session>>>,
}

pub(crate) struct App {
    ws: Workspace,

    name: String,
    branch: String,
    mapped: bool,
    actors: Mutex<HashMap<String, Actor>>,
    consoles: crate::console::Consoles,
    pub devices: Devices,
}
type Shared = Arc<App>;
async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, Code> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .map_err(|e| {
            eprintln!("Studio: {e:#}");
            Code::INTERNAL_SERVER_ERROR
        })
}

async fn guard(State(app): State<Shared>, mut req: Request, next: Next) -> Result<Response, Code> {
    let headers = req.headers();
    let origin = headers.get(header::ORIGIN);
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let host = host.ok_or(Code::FORBIDDEN)?;
    let port = host
        .strip_prefix("127.0.0.1:")
        .or_else(|| host.strip_prefix("localhost:"))
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .ok_or(Code::FORBIDDEN)?;
    if origin.is_some_and(|o| o.to_str().ok() != Some(format!("http://{host}").as_str()))
        || (req.method() == Method::POST && origin.is_none())
    {
        return Err(Code::FORBIDDEN);
    }
    let path = app.ws.home.join("workspace.json");
    let id = app.ws.id;
    if !blocking(move || Ok(load(path)?["id"] == id.to_string())).await? {
        return Err(Code::CONFLICT);
    }
    if req.uri().path().starts_with("/api/") && req.uri().path() != "/api/pair" {
        let protocol;
        let key = if req.uri().path().starts_with("/api/console/")
            || req.uri().path().starts_with("/api/streams/")
        {
            if origin.is_none() {
                return Err(Code::FORBIDDEN);
            }
            let (_, key) = headers
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split_once(','))
                .filter(|(protocol, _)| *protocol == "console.v1")
                .ok_or(Code::UNAUTHORIZED)?;
            protocol = format!("Bearer {}", key.trim());
            &protocol[..]
        } else {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|h| h.to_str().ok())
                .ok_or(Code::UNAUTHORIZED)?
        };
        let actor = app
            .actors
            .lock()
            .await
            .get(key)
            .filter(|a| a.expires > now() && a.port == port)
            .cloned()
            .ok_or(Code::UNAUTHORIZED)?;
        req.extensions_mut().insert(actor);
    }
    req.extensions_mut().insert(port);
    let mut response = next.run(req).await;
    for (key, value) in [
        ("cache-control", "no-store"),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
    ] {
        response
            .headers_mut()
            .insert(key, header::HeaderValue::from_static(value));
    }
    Ok(response)
}

async fn window_ticket(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> Result<Json<String>, Code> {
    blocking(move || crate::instance::mint(app.ws.id, actor.port))
        .await
        .map(Json)
}

async fn pair(
    State(app): State<Shared>,
    Extension(port): Extension<u16>,
    body: String,
) -> Result<Json<String>, Code> {
    let id = app.ws.id;
    let valid = blocking(move || crate::instance::consume(id, port, body.trim())).await?;
    if !valid {
        return Err(Code::UNAUTHORIZED);
    }
    let key = token();
    let mut actors = app.actors.lock().await;
    actors.retain(|_, a| a.expires > now());
    actors.insert(
        format!("Bearer {key}"),
        Actor {
            expires: now() + 28800.0,
            port,
            session: Arc::default(),
        },
    );
    Ok(Json(key))
}

async fn state(State(app): State<Shared>) -> Result<Json<Value>, Code> {
    blocking(move || {
        let mut data = app.ws.read(|db| store::snapshot(db, app.ws.id))?;
        data["name"] = json!(app.name);
        data["branch"] = json!(app.branch);
        data["instances"] = json!(
            instances()?
                .iter()
                .filter(|i| !app.mapped || i.mapped)
                .map(|i| json!({"id": i.id, "name": i.name, "port": i.browser}))
                .collect::<Vec<_>>()
        );
        Ok(Json(data))
    })
    .await
}

async fn events(
    State(app): State<Shared>,
    Extension(actor): Extension<Actor>,
) -> impl IntoResponse {
    let stream =
        futures_util::stream::unfold((app, None, 0u8), move |(app, last, mut ticks)| async move {
            loop {
                if last.is_some() {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                if actor.expires <= now() {
                    return None;
                }
                let state = app.clone();
                let seq = blocking(move || {
                    state.ws.read(|db| {
                        Ok(
                            db.query_row("SELECT IFNULL(MAX(seq),0) FROM events", [], |r| {
                                r.get::<_, i64>(0)
                            })?,
                        )
                    })
                })
                .await
                .ok()?;
                ticks += 1;
                if last != Some(seq) || ticks >= 20 {
                    let event = Event::default().id(seq.to_string()).data(seq.to_string());
                    return Some((Ok::<_, Infallible>(event), (app, Some(seq), 0)));
                }
            }
        });
    Sse::new(stream)
}

async fn display(State(app): State<Shared>, Path(id): Path<uuid::Uuid>) -> Result<Response, Code> {
    let bytes = blocking(move || crate::video::frame(&app.ws, id)).await?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response())
}

async fn evidence(State(app): State<Shared>, Path(id): Path<i64>) -> Result<Response, Code> {
    use rusqlite::OptionalExtension;
    let bytes = blocking(move || {
        app.ws.read(|db| {
            Ok(db
                .query_row(
                    "SELECT content FROM evidence WHERE workspace=? AND id=?",
                    rusqlite::params![app.ws.id.to_string(), id],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?)
        })
    })
    .await?
    .ok_or(Code::NOT_FOUND)?;
    Ok(([(header::CONTENT_DISPOSITION, "attachment")], bytes).into_response())
}

async fn download(State(app): State<Shared>, Path(fmt): Path<String>) -> Result<Vec<u8>, Code> {
    use clap::ValueEnum;
    let format = Format::from_str(&fmt, false).map_err(|_| Code::NOT_FOUND)?;
    blocking(move || app.ws.read(|db| report::export(db, &app.ws, format))).await
}

#[derive(RustEmbed)]
#[folder = "$TG_STUDIO_WEB/"]
#[allow_missing = true]
struct Web;

pub(crate) fn has_assets() -> bool {
    Web::get("index.html").is_some()
}

async fn asset(uri: axum::http::Uri) -> Result<Response, Code> {
    let path = match uri.path() {
        "/" | "/plans" | "/runs" | "/experiments" | "/tests" | "/devices" | "/console"
        | "/activity" | "/reports" => "index.html",
        p if [
            "/plans/",
            "/runs/",
            "/experiments/",
            "/devices/",
            "/console/",
        ]
        .iter()
        .any(|prefix| p.starts_with(prefix)) =>
        {
            "index.html"
        }
        p if p.starts_with("/assets/") => &p[1..],
        _ => return Err(Code::NOT_FOUND),
    };
    let file = Web::get(path).ok_or(Code::NOT_FOUND)?;
    let mime = match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, mime)], file.data).into_response())
}

pub(crate) fn router(ws: Workspace, instance: &Instance) -> Result<Router> {
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .output()?;
    let app = Arc::new(App {
        name: instance.name.clone(),
        branch: String::from_utf8(branch.stdout)?.trim().to_owned(),
        mapped: instance.mapped,
        actors: Mutex::default(),
        consoles: Default::default(),
        devices: Devices::new(ws.id)?,
        ws,
    });
    tokio::spawn(crate::jobs::observe(app.ws.clone()));
    crate::agent::listen(app.ws.clone(), app.consoles.clone())?;
    let router = Router::new()
        .route(
            "/api/workbench",
            post(workbench).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/identity",
            get(|State(app): State<Shared>| async move { app.ws.id.to_string() }),
        )
        .route("/api/pair", post(pair))
        .route("/api/window", post(window_ticket))
        .route("/api/console/{id}", get(console))
        .route("/api/streams/{id}/{kind}", get(crate::device::stream))
        .route("/api/display/{id}", get(display))
        .route("/api/state", get(state))
        .route("/api/events", get(events))
        .route("/api/evidence/{id}", get(evidence))
        .route("/api/export/{fmt}", get(download))
        .route("/api/jobs", get(crate::device::list))
        .route(
            "/api/jobs/{id}/{action}",
            get(crate::device::proxy).post(crate::device::proxy),
        );
    let router = router.fallback(get(asset));
    Ok(router
        .layer(DefaultBodyLimit::max(16384))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app))
}

async fn console(
    State(app): State<Shared>,
    Path(id): Path<String>,
    Extension(actor): Extension<Actor>,
    ws: axum::extract::WebSocketUpgrade,
) -> Result<Response, Code> {
    let sender = app.consoles.sender(&id).await.ok_or(Code::NOT_FOUND)?;
    Ok(ws
        .protocols(["console.v1"])
        .max_message_size(256 * 1024)
        .on_upgrade(move |socket| async move {
            let lifetime = Duration::from_secs_f64((actor.expires - now()).max(0.0));
            let client = crate::console::Client {
                socket,
                expires: tokio::time::Instant::now() + lifetime,
            };
            let _ = sender.try_send(crate::console::Event::Join(Box::new(client)));
        }))
}

async fn workbench(State(app): State<Shared>, body: String) -> Result<Json<Value>, Code> {
    let consoles = app.consoles.clone();
    let mut response = blocking(move || {
        let result = serde_json::from_str(&body)
            .map_err(anyhow::Error::from)
            .and_then(|request| crate::experiment::request(&app.ws, &app.consoles, request));
        Ok(Json(
            result.unwrap_or_else(|e| json!({"error":format!("{e:#}")})),
        ))
    })
    .await?;
    if let Some(id) = response.0["id"].as_str()
        && response.0.get("log").is_some()
        && consoles.sender(id).await.is_some()
    {
        response.0["console"] = json!(true);
    }
    Ok(response)
}
