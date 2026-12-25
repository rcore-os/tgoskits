//! Reusable guest-loopback Mock Anthropic API server engine.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::{
    http::{
        ConnReader, HttpRequest, encode_text_sse, encode_tool_use_sse, write_json_response,
        write_sse_response,
    },
    json::Value,
};

/// Parsed `tool_result` block extracted from request `messages`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
}

/// Assistant `tool_use` call emitted by a mock handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// Parsed Anthropic API request passed to scenario handlers.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct MockRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body_json: Value,
    pub model: String,
    pub stream: bool,
    pub tools: Vec<String>,
    pub tool_results: Vec<ToolResult>,
}

/// Response action returned by a scenario handler.
#[derive(Debug, Clone)]
pub enum MockResponse {
    ToolUse(ToolCall),
    Text(String),
    JsonError { status: u16, message: String },
}

/// Observable protocol counters collected by `MockServer`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MockStats {
    pub total_requests: usize,
    pub sse_responses: usize,
    pub auth_verified: usize,
    pub tool_calls_emitted: usize,
    pub tool_results_received: usize,
    pub tool_errors_received: usize,
}

type HandlerFn = Box<dyn FnMut(&MockRequest) -> MockResponse + Send>;

struct ServerState {
    expected_api_key: String,
    stats: MockStats,
    seen_tool_result_ids: BTreeSet<String>,
    msg_seq: usize,
    last_error: Option<String>,
    handler: HandlerFn,
}

impl ServerState {
    fn set_error(&mut self, msg: String) {
        if self.last_error.is_none() {
            self.last_error = Some(msg);
        }
    }
}

/// Loopback Mock Anthropic API server bound to `127.0.0.1:0`.
pub struct MockServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    state: Arc<Mutex<ServerState>>,
    accept_thread: Option<JoinHandle<Vec<JoinHandle<()>>>>,
}

impl MockServer {
    /// Starts the mock server on `127.0.0.1:0` with API key check and request handler.
    pub fn start<F>(expected_api_key: impl Into<String>, handler: F) -> Result<Self, String>
    where
        F: FnMut(&MockRequest) -> MockResponse + Send + 'static,
    {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind 127.0.0.1:0: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ServerState {
            expected_api_key: expected_api_key.into(),
            stats: MockStats::default(),
            seen_tool_result_ids: BTreeSet::new(),
            msg_seq: 0,
            last_error: None,
            handler: Box::new(handler),
        }));

        let (shutdown_bg, state_bg) = (Arc::clone(&shutdown), Arc::clone(&state));
        let accept_thread = thread::spawn(move || {
            let mut conns = Vec::new();
            for incoming in listener.incoming() {
                if shutdown_bg.load(Ordering::SeqCst) {
                    break;
                }
                match incoming {
                    Ok(stream) => {
                        let st = Arc::clone(&state_bg);
                        conns.push(thread::spawn(move || handle_connection(stream, st)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        if let Ok(mut g) = state_bg.lock() {
                            g.set_error(format!("accept: {e}"));
                        }
                        break;
                    }
                }
            }
            conns
        });

        Ok(Self {
            port,
            shutdown,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    fn stop_threads(&mut self) -> Result<(), String> {
        let Some(handle) = self.accept_thread.take() else {
            return Ok(());
        };
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        let conns = handle
            .join()
            .map_err(|_| "mock accept thread panicked".to_string())?;
        for conn in conns {
            let _ = conn.join();
        }
        Ok(())
    }

    /// Stops accepting connections, joins worker threads, and returns protocol counters.
    pub fn shutdown(mut self) -> Result<MockStats, String> {
        self.stop_threads()?;
        let guard = self
            .state
            .lock()
            .map_err(|_| "mock state mutex poisoned".to_string())?;
        if let Some(err) = &guard.last_error {
            return Err(err.clone());
        }
        Ok(guard.stats.clone())
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let _ = self.stop_threads();
    }
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<ServerState>>) {
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let req = match ConnReader::new(read_clone).read_request() {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(err) => return reply_bad_request(&mut stream, &state, format!("HTTP parse: {err}")),
    };
    let parsed = match build_mock_request(&req) {
        Ok(r) => r,
        Err(err) => {
            return reply_bad_request(
                &mut stream,
                &state,
                format!("JSON parse {}: {err}", req.path),
            );
        }
    };

    let (response, msg_id) = {
        let Ok(mut guard) = state.lock() else {
            return;
        };
        guard.stats.total_requests += 1;
        if req.header("x-api-key") != Some(guard.expected_api_key.as_str()) {
            let msg = format!("unauthorized x-api-key on {}", parsed.path);
            guard.set_error(msg.clone());
            drop(guard);
            let _ = write_json_response(&mut stream, 401, "Unauthorized", &error_json(&msg));
            return;
        }
        guard.stats.auth_verified += 1;
        // Count each tool_result once by tool_use_id since Anthropic sends full history each turn.
        for tr in &parsed.tool_results {
            if guard.seen_tool_result_ids.insert(tr.tool_use_id.clone()) {
                guard.stats.tool_results_received += 1;
                if tr.is_error {
                    guard.stats.tool_errors_received += 1;
                }
            }
        }
        guard.msg_seq += 1;
        let msg_id = format!("msg_mock_{}", guard.msg_seq);
        let resp = (guard.handler)(&parsed);
        match &resp {
            MockResponse::ToolUse(_) => {
                guard.stats.sse_responses += 1;
                guard.stats.tool_calls_emitted += 1;
            }
            MockResponse::Text(_) => guard.stats.sse_responses += 1,
            MockResponse::JsonError { message, .. } => guard.set_error(message.clone()),
        }
        (resp, msg_id)
    };

    let model = if parsed.model.is_empty() {
        "claude-opus-5-5"
    } else {
        &parsed.model
    };
    match response {
        MockResponse::ToolUse(call) => {
            let ev = encode_tool_use_sse(model, &msg_id, &call.id, &call.name, &call.input);
            if let Err(e) = write_sse_response(&mut stream, &ev) {
                record_error(&state, format!("write SSE: {e}"));
            }
        }
        MockResponse::Text(text) => {
            let ev = encode_text_sse(model, &msg_id, &text);
            if let Err(e) = write_sse_response(&mut stream, &ev) {
                record_error(&state, format!("write SSE: {e}"));
            }
        }
        MockResponse::JsonError { status, message } => {
            let reason = if status == 404 {
                "Not Found"
            } else {
                "Bad Request"
            };
            let _ = write_json_response(&mut stream, status, reason, &error_json(&message));
        }
    }
}

fn reply_bad_request(stream: &mut TcpStream, state: &Arc<Mutex<ServerState>>, msg: String) {
    record_error(state, msg.clone());
    let _ = write_json_response(stream, 400, "Bad Request", &error_json(&msg));
}

fn record_error(state: &Arc<Mutex<ServerState>>, msg: String) {
    if let Ok(mut guard) = state.lock() {
        guard.set_error(msg);
    }
}

fn error_json(message: &str) -> String {
    format!(
        r#"{{"type":"error","error":{{"type":"invalid_request_error","message":{}}}}}"#,
        Value::from(message).to_json_string()
    )
}

fn build_mock_request(req: &HttpRequest) -> Result<MockRequest, String> {
    let body_json = if req.body.is_empty() {
        Value::Null
    } else {
        Value::parse(std::str::from_utf8(&req.body).map_err(|_| "non-UTF-8 HTTP body")?)?
    };
    let model = body_json.get_str("model").unwrap_or("").to_string();
    let stream = body_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tools = body_json
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| t.get_str("name"))
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect();
    let tool_results = extract_tool_results(&body_json);
    Ok(MockRequest {
        method: req.method.clone(),
        path: req.path.clone(),
        headers: req.headers.clone(),
        body_json,
        model,
        stream,
        tools,
        tool_results,
    })
}

fn extract_tool_results(body: &Value) -> Vec<ToolResult> {
    let mut results = Vec::new();
    for msg in body
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for block in msg
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if block.get_str("type") != Some("tool_result") {
                continue;
            }
            let content = match block.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(|i| i.get_str("text"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            results.push(ToolResult {
                tool_use_id: block.get_str("tool_use_id").unwrap_or("").to_string(),
                content,
                is_error: block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    fn post_messages(port: u16, body: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let req = format!(
            "POST /v1/messages?beta=true HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nx-api-key: \
             sk-test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).expect("write");
        let mut resp = String::new();
        stream.read_to_string(&mut resp).expect("read");
        resp
    }

    #[test]
    fn drives_multiturn_tool_cycle_and_tracks_stats() {
        let server = MockServer::start("sk-test", |req| {
            assert_eq!(req.path, "/v1/messages");
            assert!(req.stream);
            if req.tool_results.is_empty() {
                MockResponse::ToolUse(ToolCall {
                    id: "toolu_1".into(),
                    name: "Write".into(),
                    input: Value::obj([("file_path", "/tmp/a.c".into())]),
                })
            } else {
                assert_eq!(req.tool_results[0].tool_use_id, "toolu_1");
                assert!(!req.tool_results[0].is_error);
                MockResponse::Text("DONE".into())
            }
        })
        .expect("start mock");

        let r1 = post_messages(
            server.port(),
            r#"{"model":"claude-opus-5-5","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        );
        assert!(r1.contains("HTTP/1.1 200 OK") && r1.contains("input_json_delta"));

        let r2 = post_messages(
            server.port(),
            r#"{"model":"claude-opus-5-5","stream":true,"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}]}"#,
        );
        assert!(
            r2.contains("text_delta")
                && r2.contains(r#""text":"D""#)
                && r2.contains(r#""text":"NE""#)
        );

        assert_eq!(
            server.shutdown().expect("shutdown"),
            MockStats {
                total_requests: 2,
                sse_responses: 2,
                auth_verified: 2,
                tool_calls_emitted: 1,
                tool_results_received: 1,
                tool_errors_received: 0,
            }
        );
    }
}
