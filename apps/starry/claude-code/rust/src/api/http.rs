//! Plaintext HTTP/1.1 transport for the Anthropic Messages API.
//!
//! TLS is intentionally not bundled: `https://` base URLs are rejected with
//! guidance to use `--mock` or a local plaintext endpoint, keeping the
//! dependency surface small and the offline path honest.

use std::{
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use serde::Serialize;
use serde_json::Value;

use super::{
    ChatRequest, ClaudeApi, StreamCallbacks,
    protocol::{ApiResponse, ContentBlock, ToolSpec},
    sse::SseParser,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const READ_TIMEOUT: Duration = Duration::from_millis(250);
const RESPONSE_DEADLINE: Duration = Duration::from_secs(60);

/// Messages API client over a raw TCP socket.
pub struct HttpApi {
    host: String,
    port: u16,
    path_prefix: String,
    api_key: String,
    model: String,
}

/// Debug output redacts the API key so credentials never reach logs.
impl std::fmt::Debug for HttpApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpApi")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path_prefix", &self.path_prefix)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .finish()
    }
}

impl HttpApi {
    /// Build a client for a plaintext `http://` base URL.
    pub fn new(
        base_url: impl AsRef<str>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let (host, port, path_prefix) = parse_base_url(base_url.as_ref())?;
        Ok(Self {
            host,
            port,
            path_prefix,
            api_key: api_key.into(),
            model: model.into(),
        })
    }

    /// Configure from `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`,
    /// and `ANTHROPIC_MODEL`. No key material is hardcoded anywhere.
    pub fn from_env() -> anyhow::Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .context("ANTHROPIC_API_KEY is not set; export a key or run with --mock")?;
        let base_url = std::env::var("ANTHROPIC_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".to_string());
        let model =
            std::env::var("ANTHROPIC_MODEL").unwrap_or_else(|_| "claude-sonnet-4-5".to_string());
        Self::new(base_url, api_key, model)
    }

    fn request_path(&self) -> String {
        format!("{}/v1/messages", self.path_prefix)
    }

    fn connect(&self) -> anyhow::Result<TcpStream> {
        let stream = TcpStream::connect((self.host.as_str(), self.port)).with_context(|| {
            format!(
                "failed to connect to {}:{} — is the API endpoint reachable?",
                self.host, self.port
            )
        })?;
        stream
            .set_read_timeout(Some(READ_TIMEOUT))
            .context("failed to set socket read timeout")?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    fn send_request(
        &self,
        stream: &mut TcpStream,
        body: &[u8],
        accept: &str,
    ) -> anyhow::Result<()> {
        let mut request = Vec::new();
        write!(request, "POST {} HTTP/1.1\r\n", self.request_path())?;
        let host_header = if self.port == 80 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        write!(request, "Host: {host_header}\r\n")?;
        write!(request, "x-api-key: {}\r\n", self.api_key)?;
        write!(request, "anthropic-version: {ANTHROPIC_VERSION}\r\n")?;
        write!(request, "content-type: application/json\r\n")?;
        write!(request, "accept: {accept}\r\n")?;
        write!(request, "connection: close\r\n")?;
        write!(request, "content-length: {}\r\n\r\n", body.len())?;
        request.extend_from_slice(body);
        stream
            .write_all(&request)
            .context("failed to write API request")?;
        Ok(())
    }

    fn wire_body(&self, request: &ChatRequest, stream: bool) -> anyhow::Result<Vec<u8>> {
        #[derive(Serialize)]
        struct MessagesRequest<'a> {
            model: &'a str,
            system: &'a str,
            messages: &'a [super::protocol::Message],
            tools: &'a [ToolSpec],
            max_tokens: u32,
            stream: bool,
        }
        serde_json::to_vec(&MessagesRequest {
            model: &self.model,
            system: &request.system,
            messages: &request.messages,
            tools: &request.tools,
            max_tokens: request.max_tokens,
            stream,
        })
        .context("failed to serialize API request")
    }
}

impl ClaudeApi for HttpApi {
    fn complete(&mut self, request: &ChatRequest) -> anyhow::Result<ApiResponse> {
        let body = self.wire_body(request, false)?;
        let mut stream = self.connect()?;
        self.send_request(&mut stream, &body, "application/json")?;

        let raw = read_until_eof(&mut stream)?;
        let head = parse_head(&raw).context("connection closed before an HTTP response head")?;
        let payload = &raw[head.body_start..];
        if head.status != 200 {
            bail!("HTTP {}: {}", head.status, truncate(payload));
        }
        serde_json::from_slice(payload).context("failed to parse API response JSON")
    }

    fn stream(
        &mut self,
        request: &ChatRequest,
        callbacks: &mut StreamCallbacks<'_>,
    ) -> anyhow::Result<ApiResponse> {
        let body = self.wire_body(request, true)?;
        let mut stream = self.connect()?;
        self.send_request(&mut stream, &body, "text/event-stream")?;

        let mut head: Option<ResponseHead> = None;
        let mut head_buf: Vec<u8> = Vec::new();
        let mut error_body: Vec<u8> = Vec::new();
        let mut parser = SseParser::new();
        let mut text = String::new();
        let mut tool_uses: Vec<ContentBlock> = Vec::new();
        let mut stop_reason: Option<String> = None;

        let started = Instant::now();
        let mut chunk = [0u8; 8192];
        loop {
            if callbacks.is_cancelled() {
                bail!("stream cancelled by user");
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    callbacks.tick();
                    if callbacks.is_cancelled() {
                        bail!("stream cancelled by user");
                    }
                    let non_200 = head.as_ref().is_some_and(|parsed| parsed.status != 200);
                    if head.is_none() {
                        head_buf.extend_from_slice(&chunk[..count]);
                        if let Some(parsed) = parse_head(&head_buf) {
                            let rest = head_buf.split_off(parsed.body_start);
                            let status_ok = parsed.status == 200;
                            head = Some(parsed);
                            if status_ok {
                                feed_sse(
                                    &rest,
                                    &mut parser,
                                    &mut text,
                                    &mut tool_uses,
                                    &mut stop_reason,
                                    callbacks,
                                );
                            } else {
                                error_body = rest;
                            }
                        }
                    } else if non_200 {
                        error_body.extend_from_slice(&chunk[..count]);
                    } else {
                        feed_sse(
                            &chunk[..count],
                            &mut parser,
                            &mut text,
                            &mut tool_uses,
                            &mut stop_reason,
                            callbacks,
                        );
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    callbacks.tick();
                    if callbacks.is_cancelled() {
                        bail!("stream cancelled by user");
                    }
                    if started.elapsed() > RESPONSE_DEADLINE {
                        bail!("timed out waiting for a streaming API response");
                    }
                }
                Err(error) => return Err(error).context("failed to read streaming API response"),
            }
        }

        match &head {
            Some(parsed) if parsed.status != 200 => {
                bail!("HTTP {}: {}", parsed.status, truncate(&error_body))
            }
            Some(_) => {}
            None => bail!("connection closed before an HTTP response head"),
        }

        // Dispatch a trailing event that lacked its final blank line.
        feed_sse(
            b"\n\n",
            &mut parser,
            &mut text,
            &mut tool_uses,
            &mut stop_reason,
            callbacks,
        );

        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        content.extend(tool_uses);
        Ok(ApiResponse {
            stop_reason,
            content,
        })
    }
}

fn feed_sse(
    bytes: &[u8],
    parser: &mut SseParser,
    text: &mut String,
    tool_uses: &mut Vec<ContentBlock>,
    stop_reason: &mut Option<String>,
    callbacks: &mut StreamCallbacks<'_>,
) {
    for data in parser.feed(bytes) {
        handle_event(&data, text, tool_uses, stop_reason, callbacks);
    }
}

fn handle_event(
    data: &str,
    text: &mut String,
    tool_uses: &mut Vec<ContentBlock>,
    stop_reason: &mut Option<String>,
    callbacks: &mut StreamCallbacks<'_>,
) {
    if data == "[DONE]" {
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return; // Non-JSON keep-alives are not model output.
    };
    match value.get("type").and_then(Value::as_str) {
        Some("content_block_delta") => {
            let delta = &value["delta"];
            if delta["type"] == "text_delta"
                && let Some(chunk) = delta["text"].as_str()
            {
                callbacks.text(chunk);
                text.push_str(chunk);
            }
        }
        Some("content_block_start") => {
            let block = &value["content_block"];
            if block["type"] == "tool_use" {
                tool_uses.push(ContentBlock::ToolUse {
                    id: block["id"].as_str().unwrap_or_default().to_string(),
                    name: block["name"].as_str().unwrap_or_default().to_string(),
                    input: block["input"].clone(),
                });
            }
        }
        Some("message_delta") => {
            if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                *stop_reason = Some(reason.to_string());
            }
        }
        _ => {}
    }
}

fn read_until_eof(stream: &mut TcpStream) -> anyhow::Result<Vec<u8>> {
    let started = Instant::now();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(raw),
            Ok(count) => raw.extend_from_slice(&chunk[..count]),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                if started.elapsed() > RESPONSE_DEADLINE {
                    bail!("timed out waiting for an API response");
                }
            }
            Err(error) => return Err(error).context("failed to read API response"),
        }
    }
}

struct ResponseHead {
    status: u16,
    body_start: usize,
}

fn parse_head(raw: &[u8]) -> Option<ResponseHead> {
    let head_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .or_else(|| {
            raw.windows(2)
                .position(|window| window == b"\n\n")
                .map(|index| index + 2)
        })?;
    let head = String::from_utf8_lossy(&raw[..head_end]);
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    Some(ResponseHead {
        status,
        body_start: head_end,
    })
}

fn truncate(payload: &[u8]) -> String {
    const MAX: usize = 512;
    let text = String::from_utf8_lossy(payload);
    if text.len() <= MAX {
        text.into_owned()
    } else {
        let mut end = MAX;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    }
}

fn parse_base_url(base: &str) -> anyhow::Result<(String, u16, String)> {
    let Some(rest) = base.strip_prefix("http://") else {
        if base.starts_with("https://") {
            bail!(
                "TLS is not bundled in the claude-code harness; set ANTHROPIC_BASE_URL \
                 to a plaintext http:// endpoint or run with --mock"
            );
        }
        bail!("base URL must start with http:// (got {base})");
    };
    let (authority, prefix) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        bail!("base URL has no host: {base}");
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port.parse::<u16>()
                .with_context(|| format!("invalid port in base URL: {base}"))?,
        ),
        None => (authority.to_string(), 80),
    };
    Ok((host, port, prefix.trim_end_matches('/').to_string()))
}
