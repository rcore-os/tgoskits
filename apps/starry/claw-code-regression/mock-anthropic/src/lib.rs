pub mod http;
pub mod json;

use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
};

use json::Json;

const CLAW_PATH: &str = "/tmp/claw";
const WORK_DIR: &str = "/tmp/work";
const DEFAULT_MODEL: &str = "claude-sonnet-4-6";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRequest {
    pub path: String,
    pub model: String,
    pub stream: bool,
    pub auth_present: bool,
    pub user_prompt: String,
    pub tool_results: Vec<ToolResult>,
    pub request_seq: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockReply {
    Text(String),
    Tools(Vec<ToolCall>),
    HttpError {
        status: u16,
        reason: &'static str,
        error_type: &'static str,
        message: &'static str,
        retry_after: Option<&'static str>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MockStats {
    pub total_requests: usize,
    pub sse_requests: usize,
    pub auth_checked: usize,
    pub injected_429: usize,
    pub tool_calls_emitted: usize,
    pub tool_results_received: usize,
    pub tool_errors_observed: usize,
    pub peak_concurrency: usize,
    pub distinct_prompts: Vec<String>,
}

#[derive(Default)]
struct StatsInner {
    stats: MockStats,
    seen_results: BTreeSet<String>,
    seen_errors: BTreeSet<String>,
}

struct ServerState {
    stop: AtomicBool,
    active_conns: AtomicUsize,
    next_seq: AtomicUsize,
    inner: Mutex<StatsInner>,
}

struct ActiveGuard<'a>(&'a AtomicUsize);
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct MockServer {
    addr: SocketAddr,
    state: Arc<ServerState>,
    acceptor: Option<JoinHandle<()>>,
}

impl MockServer {
    pub fn start<F>(handler: F) -> io::Result<Self>
    where
        F: Fn(&TurnRequest) -> MockReply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let state = Arc::new(ServerState {
            stop: AtomicBool::new(false),
            active_conns: AtomicUsize::new(0),
            next_seq: AtomicUsize::new(0),
            inner: Mutex::new(StatsInner::default()),
        });
        let handler = Arc::new(handler);
        let acc_state = Arc::clone(&state);
        let acceptor = thread::spawn(move || {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if acc_state.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let (st, h) = (Arc::clone(&acc_state), Arc::clone(&handler));
                        thread::spawn(move || {
                            let _ = handle_connection(stream, &st, &*h);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            state,
            acceptor: Some(acceptor),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stats(&self) -> MockStats {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.acceptor.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection<F>(mut stream: TcpStream, state: &ServerState, handler: &F) -> io::Result<()>
where
    F: Fn(&TurnRequest) -> MockReply,
{
    let req = http::read_request(&mut stream)?;
    let route = req.path.split('?').next().unwrap_or(&req.path);
    if route.ends_with("/count_tokens") {
        return send_reply(
            &mut stream,
            200,
            "OK",
            "application/json",
            &[("x-request-id", "req_count_tokens")],
            http::COUNT_TOKENS_JSON.as_bytes(),
        );
    }

    let cur = state.active_conns.fetch_add(1, Ordering::SeqCst) + 1;
    let _active = ActiveGuard(&state.active_conns);

    let root = match std::str::from_utf8(&req.body)
        .map_err(|e| e.to_string())
        .and_then(json::parse)
    {
        Ok(v) => v,
        Err(msg) => {
            let body = http::error_json("invalid_request_error", &msg);
            return send_reply(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                &[],
                body.as_bytes(),
            );
        }
    };

    let seq = state.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let turn = build_turn_request(&req, &root, seq);
    {
        let mut g = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.stats.peak_concurrency = g.stats.peak_concurrency.max(cur);
        g.stats.total_requests += 1;
        g.stats.sse_requests += usize::from(turn.stream);
        g.stats.auth_checked += usize::from(turn.auth_present);
        if !turn.user_prompt.is_empty() && !g.stats.distinct_prompts.contains(&turn.user_prompt) {
            g.stats.distinct_prompts.push(turn.user_prompt.clone());
        }
        for (i, tr) in turn.tool_results.iter().enumerate() {
            let key = if tr.tool_use_id.is_empty() {
                format!("__anon_{seq}_{i}")
            } else {
                tr.tool_use_id.clone()
            };
            if g.seen_results.insert(key.clone()) {
                g.stats.tool_results_received += 1;
            }
            if tr.is_error && g.seen_errors.insert(key) {
                g.stats.tool_errors_observed += 1;
            }
        }
    }

    let reply = handler(&turn);
    {
        let mut g = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &reply {
            MockReply::Tools(calls) => g.stats.tool_calls_emitted += calls.len(),
            MockReply::HttpError { status: 429, .. } => g.stats.injected_429 += 1,
            _ => {}
        }
    }

    let req_id = format!("req_mock_{seq}");
    let msg_id = format!("msg_mock_{seq}");
    let (status, reason, ctype, retry_after, body) = match reply {
        MockReply::Text(t) if turn.stream => (
            200,
            "OK",
            "text/event-stream",
            None,
            http::text_sse(&turn.model, &msg_id, &t),
        ),
        MockReply::Text(t) => (
            200,
            "OK",
            "application/json",
            None,
            http::text_json(&turn.model, &msg_id, &t),
        ),
        MockReply::Tools(c) if turn.stream => (
            200,
            "OK",
            "text/event-stream",
            None,
            http::tool_uses_sse(&turn.model, &msg_id, &c),
        ),
        MockReply::Tools(c) => (
            200,
            "OK",
            "application/json",
            None,
            http::tool_uses_json(&turn.model, &msg_id, &c),
        ),
        MockReply::HttpError {
            status,
            reason,
            error_type,
            message,
            retry_after,
        } => (
            status,
            reason,
            "application/json",
            retry_after,
            http::error_json(error_type, message),
        ),
    };
    let mut headers = vec![("x-request-id", req_id.as_str())];
    if let Some(ra) = retry_after {
        headers.push(("Retry-After", ra));
    }
    send_reply(
        &mut stream,
        status,
        reason,
        ctype,
        &headers,
        body.as_bytes(),
    )
}

fn send_reply(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    http::write_response(stream, status, reason, content_type, headers, body)?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn build_turn_request(req: &http::HttpRequest, root: &Json, request_seq: usize) -> TurnRequest {
    let model = root
        .get("model")
        .and_then(Json::as_str)
        .unwrap_or(DEFAULT_MODEL)
        .into();
    let stream = root.get("stream").and_then(Json::as_bool).unwrap_or(false);
    let auth_present = req
        .headers
        .get("authorization")
        .or_else(|| req.headers.get("x-api-key"))
        .is_some_and(|v| !v.is_empty());

    let (mut user_prompt, mut tool_results) = (String::new(), Vec::new());
    for msg in root.get("messages").and_then(Json::as_arr).unwrap_or(&[]) {
        if user_prompt.is_empty() && msg.get("role").and_then(Json::as_str) == Some("user") {
            if let Some(t) = msg
                .get("content")
                .and_then(extract_text)
                .filter(|s| !s.is_empty())
            {
                user_prompt = t;
            }
        }
        for b in msg.get("content").and_then(Json::as_arr).unwrap_or(&[]) {
            if b.get("type").and_then(Json::as_str) == Some("tool_result") {
                tool_results.push(ToolResult {
                    tool_use_id: b
                        .get("tool_use_id")
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .into(),
                    content: b.get("content").and_then(extract_text).unwrap_or_default(),
                    is_error: b.get("is_error").and_then(Json::as_bool).unwrap_or(false),
                });
            }
        }
    }
    TurnRequest {
        path: req.path.clone(),
        model,
        stream,
        auth_present,
        user_prompt,
        tool_results,
        request_seq,
    }
}

fn extract_text(val: &Json) -> Option<String> {
    match val {
        Json::Str(s) => Some(s.clone()),
        Json::Arr(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| match item.get("type").and_then(Json::as_str) {
                    Some("text") => item.get("text").and_then(Json::as_str).map(str::to_string),
                    Some("json") => item.get("value").map(Json::to_compact_string),
                    _ => None,
                })
                .collect();
            Some(parts.join("\n"))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClawRun {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn prepare_workspace(claw_bytes: &[u8]) {
    let _ = fs::remove_file(CLAW_PATH);
    fs::write(CLAW_PATH, claw_bytes).expect("failed to write /tmp/claw");
    fs::set_permissions(CLAW_PATH, fs::Permissions::from_mode(0o755))
        .expect("failed to chmod /tmp/claw");
    let _ = fs::remove_dir_all(WORK_DIR);
    fs::create_dir_all(format!("{WORK_DIR}/.git/refs/heads")).expect("create git refs");
    fs::create_dir_all(format!("{WORK_DIR}/.git/objects")).expect("create git objects");
    fs::write(format!("{WORK_DIR}/.git/HEAD"), "ref: refs/heads/master\n").expect("write HEAD");
    fs::write(
        format!("{WORK_DIR}/.git/config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
    )
    .expect("write git config");
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

pub fn uses_external_api() -> bool {
    env_non_empty("CLAW_API_KEY").is_some() && env_non_empty("CLAW_API_BASE_URL").is_some()
}

pub fn run_claw(server: Option<&MockServer>, timeout_secs: u64, args: &[&str]) -> ClawRun {
    let external = uses_external_api();
    let (base_url, auth_token, model) = if external {
        (
            env::var("CLAW_API_BASE_URL").unwrap(),
            env::var("CLAW_API_KEY").unwrap(),
            env_non_empty("CLAW_API_MODEL").unwrap_or_else(|| "deepseek-chat".into()),
        )
    } else {
        let srv = server.expect("MockServer required when external API is unset");
        (srv.base_url(), "mock-claw-key".into(), DEFAULT_MODEL.into())
    };
    let mut cmd = Command::new("timeout");
    cmd.arg(timeout_secs.to_string())
        .arg(CLAW_PATH)
        .args(args)
        .current_dir(WORK_DIR)
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_AUTH_TOKEN", &auth_token)
        .env("ANTHROPIC_MODEL", &model);
    if !external {
        cmd.env_remove("ANTHROPIC_API_KEY")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
    }
    let output = cmd.output().expect("failed to run timeout /tmp/claw");
    let _ = io::stdout().write_all(&output.stdout);
    let _ = io::stderr().write_all(&output.stderr);
    ClawRun {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub fn bash_call(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "bash".into(),
        input_json: format!(r#"{{"command":{}}}"#, json::quote(command)),
    }
}

pub fn write_file_call(id: &str, path: &str, content: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "write_file".into(),
        input_json: format!(
            r#"{{"path":{},"content":{}}}"#,
            json::quote(path),
            json::quote(content)
        ),
    }
}

pub fn agent_call(id: &str, description: &str, prompt: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "Agent".into(),
        input_json: format!(
            r#"{{"description":{},"prompt":{}}}"#,
            json::quote(description),
            json::quote(prompt)
        ),
    }
}

pub fn extract_json_field(raw: &str, key: &str) -> Option<String> {
    match json::parse(raw).ok()?.get(key)? {
        Json::Str(s) => Some(s.clone()),
        Json::Num(n) => Some(n.clone()),
        Json::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn extract_bash_stdout(tool_result_content: &str) -> String {
    extract_json_field(tool_result_content, "stdout")
        .unwrap_or_else(|| tool_result_content.to_string())
}

/// Extracts the Bash exit code from Claw's structured `returnCodeInterpretation` field.
pub fn extract_bash_exit_code(tool_result_content: &str) -> Option<i32> {
    let root = json::parse(tool_result_content).ok()?;
    if root.get("interrupted") == Some(&json::Json::Bool(true)) {
        return None;
    }
    match root.get("returnCodeInterpretation")? {
        json::Json::Null => Some(0),
        json::Json::Str(s) => s.strip_prefix("exit_code:")?.trim().parse::<i32>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, sync::Barrier};

    use super::*;

    fn post(addr: &str, path: &str, body: &str) -> String {
        let host = addr.strip_prefix("http://").unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer k\r\nContent-Length: \
             {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    fn sse_text(resp: &str) -> String {
        resp.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| {
                json::parse(d)
                    .ok()?
                    .get("delta")?
                    .get("text")?
                    .as_str()
                    .map(str::to_string)
            })
            .collect()
    }

    #[test]
    fn mock_server_roundtrip_429_dedup_and_count_tokens() {
        let srv = MockServer::start(|req| match (req.request_seq, req.tool_results.len()) {
            (1, _) => MockReply::HttpError {
                status: 429,
                reason: "Too Many Requests",
                error_type: "rate_limit_error",
                message: "simulated",
                retry_after: Some("0"),
            },
            (_, 0) => MockReply::Tools(vec![bash_call("t1", "echo hi")]),
            (_, 1) => MockReply::Tools(vec![write_file_call("t2", "/tmp/work/x", "ok")]),
            _ => MockReply::Text(format!(
                "out={}",
                extract_bash_stdout(&req.tool_results[0].content)
            )),
        })
        .unwrap();

        let ct = post(
            &srv.base_url(),
            "/v1/messages/count_tokens",
            r#"{"messages":[]}"#,
        );
        assert!(ct.starts_with("HTTP/1.1 200 OK") && ct.contains(r#"{"input_tokens":16}"#));

        let m0 = r#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"go"}]}"#;
        let r1 = post(&srv.base_url(), "/v1/messages", m0);
        assert!(r1.starts_with("HTTP/1.1 429 Too Many Requests") && r1.contains("Retry-After: 0"));
        assert!(post(&srv.base_url(), "/v1/messages", m0).contains("input_json_delta"));

        let m1 = r#"{"stream":true,"messages":[{"role":"user","content":[{"type":"text","text":"go"}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"{\"stdout\":\"hi\\n\"}"}]}]}]}"#;
        assert!(post(&srv.base_url(), "/v1/messages", m1).contains("write_file"));

        let m2 = r#"{"stream":false,"messages":[{"role":"user","content":"go"},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"{\"stdout\":\"hi\\n\"}"},{"type":"tool_result","tool_use_id":"t2","content":"ok"}]}]}"#;
        assert!(post(&srv.base_url(), "/v1/messages", m2).contains("out=hi\\n"));

        let st = srv.stats();
        assert_eq!(
            (
                st.total_requests,
                st.sse_requests,
                st.auth_checked,
                st.injected_429
            ),
            (4, 3, 4, 1)
        );
        assert_eq!(
            (
                st.tool_calls_emitted,
                st.tool_results_received,
                st.tool_errors_observed
            ),
            (2, 2, 1)
        );
        assert_eq!(st.distinct_prompts, vec!["go"]);
    }

    #[test]
    fn mock_server_concurrency_and_helpers() {
        let bar = Arc::new(Barrier::new(2));
        let b = Arc::clone(&bar);
        let srv = MockServer::start(move |req| {
            b.wait();
            MockReply::Text(req.user_prompt.clone())
        })
        .unwrap();

        let (u1, u2) = (srv.base_url(), srv.base_url());
        let h1 = thread::spawn(move || {
            post(
                &u1,
                "/v1/messages",
                r#"{"stream":true,"messages":[{"role":"user","content":"SUBAGENT_A"}]}"#,
            )
        });
        let h2 = thread::spawn(move || {
            post(
                &u2,
                "/v1/messages",
                r#"{"stream":true,"messages":[{"role":"user","content":"SUBAGENT_B"}]}"#,
            )
        });
        assert_eq!(sse_text(&h1.join().unwrap()), "SUBAGENT_A");
        assert_eq!(sse_text(&h2.join().unwrap()), "SUBAGENT_B");

        let st = srv.stats();
        assert!(st.peak_concurrency >= 2 && st.distinct_prompts.len() == 2);
        let ag = agent_call("a1", "d", "SUBAGENT_A");
        assert_eq!(
            extract_json_field(&ag.input_json, "prompt").as_deref(),
            Some("SUBAGENT_A")
        );
        assert_eq!(extract_bash_stdout(r#"{"stdout":"42\n"}"#), "42\n");
        assert_eq!(extract_bash_stdout("raw"), "raw");
    }

    #[test]
    fn extracts_bash_exit_code_from_return_code_interpretation() {
        assert_eq!(
            extract_bash_exit_code(
                r#"{"stdout":"ok\n","interrupted":false,"returnCodeInterpretation":null}"#
            ),
            Some(0)
        );
        assert_eq!(
            extract_bash_exit_code(r#"{"stdout":"","returnCodeInterpretation":"exit_code:127"}"#),
            Some(127)
        );
        assert_eq!(
            extract_bash_exit_code(r#"{"stdout":"","returnCodeInterpretation":"exit_code:1"}"#),
            Some(1)
        );
        assert_eq!(
            extract_bash_exit_code(
                r#"{"interrupted":true,"returnCodeInterpretation":"exit_code:1"}"#
            ),
            None
        );
        assert_eq!(extract_bash_exit_code(r#"{"stdout":"ok\n"}"#), None);
        assert_eq!(
            extract_bash_exit_code(r#"{"returnCodeInterpretation":"signal:9"}"#),
            None
        );
        assert_eq!(extract_bash_exit_code("non-json"), None);
    }
}
