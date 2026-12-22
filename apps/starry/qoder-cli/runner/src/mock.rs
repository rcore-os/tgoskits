//! Loopback mock Qoder backend and deterministic SSE chat stream for the L2 scenario.

use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::http::{ConnReader, HttpRequest, json_string, write_response, write_sse_stream};

pub const ACCESS_TOKEN: &str = "qoder-l2-access-token";
pub const PERSONAL_TOKEN: &str = "test-token";
pub const MODEL_KEY: &str = "qoder-l2-mock-model";
pub const EXPECTED_HELLO_OK: &str = "QODER_L2_HELLO_OK";
pub const EXPECTED_TASK_DONE: &str = "QODER_L2_TASK_DONE";
pub const EXPECTED_HELLO_C: &str = "#include <stdio.h>\nint main(void) {\n    \
                                    printf(\"QODER_L2_HELLO_OK\\n\");\n    return 0;\n}\n";

/// Protocol counters and scenario assertions collected by `MockServer`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MockStats {
    pub token_exchange_requests: usize,
    pub userinfo_requests: usize,
    pub model_list_requests: usize,
    pub inference_requests: usize,
    pub other_requests: usize,
    pub write_result_verified: bool,
    pub bash_result_verified: bool,
    pub errors: Vec<String>,
}

struct ServerState {
    expected_personal_token: String,
    work_dir: PathBuf,
    next_inference_seq: usize,
    interactive: bool,
    stats: MockStats,
}

impl ServerState {
    fn record_error(&mut self, msg: impl Into<String>) {
        self.stats.errors.push(msg.into());
    }
}

/// Loopback mock Qoder API server bound to `127.0.0.1:0`.
pub struct MockServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    state: Arc<Mutex<ServerState>>,
    accept_thread: Option<JoinHandle<Vec<JoinHandle<()>>>>,
}

impl MockServer {
    pub fn start(
        expected_personal_token: impl Into<String>,
        work_dir: PathBuf,
    ) -> Result<Self, String> {
        Self::start_for(expected_personal_token, work_dir, false)
    }

    pub fn start_interactive(work_dir: PathBuf) -> Result<Self, String> {
        Self::start_for(PERSONAL_TOKEN, work_dir, true)
    }

    fn start_for(
        expected_personal_token: impl Into<String>,
        work_dir: PathBuf,
        interactive: bool,
    ) -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind 127.0.0.1:0: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ServerState {
            expected_personal_token: expected_personal_token.into(),
            work_dir,
            next_inference_seq: 0,
            interactive,
            stats: MockStats::default(),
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
                        if let Ok(mut guard) = state_bg.lock() {
                            guard.record_error(format!("accept: {e}"));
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

    pub fn shutdown(mut self) -> Result<MockStats, String> {
        self.stop_threads()?;
        let guard = self
            .state
            .lock()
            .map_err(|_| "mock state mutex poisoned".to_string())?;
        Ok(guard.stats.clone())
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        let _ = self.stop_threads();
    }
}

fn record_error(state: &Arc<Mutex<ServerState>>, msg: impl Into<String>) {
    if let Ok(mut guard) = state.lock() {
        guard.record_error(msg);
    }
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<ServerState>>) {
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = ConnReader::new(read_clone);
    let req = match reader.read_request() {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(err) => {
            record_error(&state, format!("HTTP parse: {err}"));
            let _ = write_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                r#"{"error":"bad request"}"#,
            );
            return;
        }
    };

    match req.path.as_str() {
        "/api/v1/jobToken/exchange" => handle_exchange(&mut stream, &state, &req),
        "/api/v1/userinfo" => handle_userinfo(&mut stream, &state, &req),
        "/api/v1/organizations/qoder-l2-org/tags"
            if state.lock().is_ok_and(|state| state.interactive) =>
        {
            let _ = write_response(&mut stream, 200, "OK", "application/json", r#"{"tags":[]}"#);
        }
        "/algo/api/v2/model/list" => handle_model_list(&mut stream, &state, &req),
        "/algo/api/v2/service/pro/sse/agent_chat_generation" => {
            handle_inference(&mut stream, &state, &req)
        }
        _ => {
            if let Ok(mut guard) = state.lock() {
                guard.stats.other_requests += 1;
            }
            let _ = write_response(
                &mut stream,
                404,
                "Not Found",
                "application/json",
                r#"{"error":"mock route not found"}"#,
            );
        }
    }
}

fn handle_exchange(stream: &mut TcpStream, state: &Arc<Mutex<ServerState>>, req: &HttpRequest) {
    let body = String::from_utf8_lossy(&req.body);
    let expected_needle = {
        let guard = match state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        format!("\"personal_token\":\"{}\"", guard.expected_personal_token)
    };
    if req.method != "POST" {
        record_error(state, format!("exchange: unexpected method {}", req.method));
    } else if !body.contains(&expected_needle) {
        record_error(state, "exchange: personal_token mismatch");
    } else if let Ok(mut guard) = state.lock() {
        guard.stats.token_exchange_requests += 1;
    }
    // Far-future explicit expiry keeps the PAT exchange single-shot for the whole run,
    // so background telemetry does not trigger a second auth lifecycle epoch.
    let body = format!(
        r#"{{"token":"{ACCESS_TOKEN}","access_token":"{ACCESS_TOKEN}","refresh_token":"qoder-l2-refresh-token","expires_in":3600,"expires_at":"2099-01-01T00:00:00Z","refresh_token_expires_in":86400,"refresh_token_expires_at":"2099-01-01T00:00:00Z"}}"#
    );
    let _ = write_response(stream, 200, "OK", "application/json", &body);
}

fn handle_userinfo(stream: &mut TcpStream, state: &Arc<Mutex<ServerState>>, req: &HttpRequest) {
    let expected_auth = format!("Bearer {ACCESS_TOKEN}");
    if req.method != "GET" {
        record_error(state, format!("userinfo: unexpected method {}", req.method));
    } else if req.header("authorization") != Some(expected_auth.as_str()) {
        record_error(
            state,
            format!(
                "userinfo: unexpected Authorization {:?}",
                req.header("authorization")
            ),
        );
    } else if let Ok(mut guard) = state.lock() {
        guard.stats.userinfo_requests += 1;
    }
    let body = r#"{"id":"qoder-l2-user","uid":"qoder-l2-user","name":"Qoder L2 Mock","email":"qoder-l2@example.invalid","organization_id":"qoder-l2-org","user_type":"personal","login_method":"qoder-pat","feature_switches":{"allow_byok":2}}"#;
    let _ = write_response(stream, 200, "OK", "application/json", body);
}

fn handle_model_list(stream: &mut TcpStream, state: &Arc<Mutex<ServerState>>, req: &HttpRequest) {
    if req.method != "GET" {
        record_error(
            state,
            format!("models.list: unexpected method {}", req.method),
        );
    } else if !req
        .header("authorization")
        .is_some_and(|v| v.starts_with("Bearer "))
    {
        record_error(state, "models.list: missing bearer authorization");
    } else if let Ok(mut guard) = state.lock() {
        guard.stats.model_list_requests += 1;
    }
    let body = format!(
        r#"{{"assistant":[{{"key":"{MODEL_KEY}","display_name":"Qoder L2 Mock","type":"free_input","max_input_tokens":128000,"is_vl":false,"is_reasoning":false,"enable":true}}]}}"#
    );
    let _ = write_response(stream, 200, "OK", "application/json", &body);
}

fn handle_inference(stream: &mut TcpStream, state: &Arc<Mutex<ServerState>>, req: &HttpRequest) {
    // Interactive startup may generate a title on the lightweight model.
    if req.header("x-model-key") == Some("lite")
        && state.lock().is_ok_and(|state| state.interactive)
    {
        let chunks = text_chunks("chatcmpl-qoder-l3-title", "Alpine conversation");
        if let Err(err) = write_sse_stream(stream, &chunks) {
            record_error(state, format!("title SSE write: {err}"));
        }
        return;
    }
    let (seq, work_dir, interactive) = match state.lock() {
        Ok(mut guard) => {
            guard.stats.inference_requests += 1;
            if req.method != "POST" {
                guard.record_error(format!("inference: unexpected method {}", req.method));
            }
            if req.header("x-model-key") != Some(MODEL_KEY) {
                guard.record_error(format!(
                    "inference: unexpected X-Model-Key {:?}",
                    req.header("x-model-key")
                ));
            }
            let seq = guard.next_inference_seq;
            guard.next_inference_seq += 1;
            (seq, guard.work_dir.clone(), guard.interactive)
        }
        Err(_) => return,
    };

    let chunks = if interactive {
        match crate::l3::reply(seq) {
            Ok(text) => text_chunks(&format!("chatcmpl-qoder-l3-{seq}"), text),
            Err(err) => {
                record_error(state, err);
                let _ = write_response(stream, 400, "Bad Request", "application/json", "{}");
                return;
            }
        }
    } else {
        match seq {
            0 => write_tool_chunks(&work_dir),
            1 => {
                let check = verify_write(&work_dir);
                let mut guard = match state.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                match check {
                    Ok(()) => guard.stats.write_result_verified = true,
                    Err(err) => guard.record_error(err),
                }
                bash_tool_chunks(&work_dir)
            }
            2 => {
                let check = verify_bash(&work_dir);
                let mut guard = match state.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                match check {
                    Ok(()) => guard.stats.bash_result_verified = true,
                    Err(err) => guard.record_error(err),
                }
                text_chunks("chatcmpl-qoder-l2-2", EXPECTED_TASK_DONE)
            }
            other => {
                record_error(state, format!("inference: unexpected request #{other}"));
                text_chunks("chatcmpl-qoder-l2-extra", "QODER_L2_UNEXPECTED_REQUEST")
            }
        }
    };

    if let Err(err) = write_sse_stream(stream, &chunks) {
        record_error(state, format!("inference SSE write: {err}"));
    }
}

fn chunk(cid: &str, delta: &str, finish_reason: &str) -> String {
    format!(
        r#"{{"id":"{cid}","choices":[{{"index":0,"delta":{delta},"finish_reason":{finish_reason}}}]}}"#
    )
}

fn text_chunks(cid: &str, text: &str) -> Vec<String> {
    let delta = format!(r#"{{"role":"assistant","content":{}}}"#, json_string(text));
    vec![chunk(cid, &delta, "null"), chunk(cid, "{}", "\"stop\"")]
}

fn tool_chunks(cid: &str, call_id: &str, tool: &str, arguments: &str) -> Vec<String> {
    let delta = format!(
        r#"{{"role":"assistant","tool_calls":[{{"index":0,"id":"{call_id}","type":"function","function":{{"name":"{tool}","arguments":{}}}}}]}}"#,
        json_string(arguments)
    );
    vec![
        chunk(cid, &delta, "null"),
        chunk(cid, "{}", "\"tool_calls\""),
    ]
}

fn write_tool_chunks(work_dir: &Path) -> Vec<String> {
    let hello_c = work_dir.join("hello.c");
    let args = format!(
        r#"{{"file_path":{},"content":{}}}"#,
        json_string(&hello_c.to_string_lossy()),
        json_string(EXPECTED_HELLO_C)
    );
    tool_chunks(
        "chatcmpl-qoder-l2-0",
        "call_qoder_l2_write_1",
        "Write",
        &args,
    )
}

fn bash_tool_chunks(work_dir: &Path) -> Vec<String> {
    let hello_c = work_dir.join("hello.c");
    let hello_bin = work_dir.join("hello");
    let command = format!(
        "gcc -Wall -Wextra -Werror {} -o {} && {}",
        shell_quote(&hello_c.to_string_lossy()),
        shell_quote(&hello_bin.to_string_lossy()),
        shell_quote(&hello_bin.to_string_lossy())
    );
    let args = format!(
        r#"{{"command":{},"description":"Compile and run hello.c"}}"#,
        json_string(&command)
    );
    tool_chunks("chatcmpl-qoder-l2-1", "call_qoder_l2_bash_2", "Bash", &args)
}

fn verify_write(work_dir: &Path) -> Result<(), String> {
    let hello_c = work_dir.join("hello.c");
    let written = fs::read_to_string(&hello_c)
        .map_err(|e| format!("read {} after Write tool: {e}", hello_c.display()))?;
    if written != EXPECTED_HELLO_C {
        return Err(format!(
            "hello.c content mismatch after Write \
             tool:\nexpected:\n{EXPECTED_HELLO_C}\ngot:\n{written}"
        ));
    }
    Ok(())
}

fn verify_bash(work_dir: &Path) -> Result<(), String> {
    verify_write(work_dir)?;
    let hello_bin = work_dir.join("hello");
    if !hello_bin.is_file() {
        return Err(format!(
            "compiled binary missing after Bash tool: {}",
            hello_bin.display()
        ));
    }
    let out = Command::new(&hello_bin)
        .output()
        .map_err(|e| format!("exec {} after Bash tool: {e}", hello_bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} exited with {} after Bash tool",
            hello_bin.display(),
            out.status
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = format!("{EXPECTED_HELLO_OK}\n");
    if stdout != expected {
        return Err(format!(
            "compiled binary output mismatch: expected {expected:?}, got {stdout:?}"
        ));
    }
    Ok(())
}

fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}
