//! Level 3 interactive PTY TUI multi-turn scenario:
//! Launch interactive `pi` (no `-p`) on a real PTY -> Turn 1 -> `TIOCSWINSZ`/`SIGWINCH`
//! resize -> Turn 2 (multi-turn history assertion) -> `/quit` clean exit.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, MockStats},
    pty::{PtySession, slice_from_offset},
    workdir::{WorkdirGuard, configure_offline_pi_cmd},
};

const API_KEY: &str = "sk-ant-test-dummy";
const PROMPT_1: &str = "PI_L3_PROMPT_1";
const PROMPT_2: &str = "PI_L3_PROMPT_2";
const TURN1_ACK: &str = "PI_L3_TURN1_ACK";
const TURN2_ACK: &str = "PI_L3_TURN2_ACK";

const INITIAL_ROWS: u16 = 40;
const INITIAL_COLS: u16 = 120;
const RESIZED_ROWS: u16 = 30;
const RESIZED_COLS: u16 = 100;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct L3State {
    turn1_seen: usize,
    turn2_seen: usize,
    turn2_history_verified: bool,
}

fn bad_req(msg: impl Into<String>) -> MockResponse {
    MockResponse::JsonError {
        status: 400,
        message: msg.into(),
    }
}

fn extract_message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let mut joined = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                {
                    if !joined.is_empty() {
                        joined.push('\n');
                    }
                    joined.push_str(text);
                }
            }
            joined
        }
        _ => String::new(),
    }
}

fn extract_roles_and_texts(body: &Value) -> Vec<(String, String)> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    messages
        .iter()
        .filter_map(|msg| {
            let role = msg.get("role")?.as_str()?.to_string();
            let text = msg
                .get("content")
                .map(extract_message_text)
                .unwrap_or_default();
            Some((role, text))
        })
        .collect()
}

fn handle_l3_request(req: &MockRequest, state: &Mutex<L3State>) -> MockResponse {
    if req.method != "POST" || (req.path != "/v1/messages" && req.path != "/messages") {
        return MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        };
    }
    let entries = extract_roles_and_texts(&req.body_json);
    let user_has_p1 = entries
        .iter()
        .position(|(r, t)| r == "user" && t.contains(PROMPT_1));
    let assistant_has_ack1 = entries
        .iter()
        .position(|(r, t)| r == "assistant" && t.contains(TURN1_ACK));
    let user_has_p2 = entries
        .iter()
        .position(|(r, t)| r == "user" && t.contains(PROMPT_2));

    let mut st = match state.lock() {
        Ok(g) => g,
        Err(_) => return bad_req("l3 state mutex poisoned"),
    };

    if let (Some(i1), Some(ia), Some(i2)) = (user_has_p1, assistant_has_ack1, user_has_p2) {
        if !(i1 < ia && ia < i2) {
            return bad_req("unexpected turn order in multi-turn history");
        }
        st.turn2_seen += 1;
        st.turn2_history_verified = true;
        return MockResponse::Text(TURN2_ACK.to_string());
    }

    if user_has_p1.is_some() && assistant_has_ack1.is_none() && user_has_p2.is_none() {
        st.turn1_seen += 1;
        return MockResponse::Text(TURN1_ACK.to_string());
    }

    bad_req(format!(
        "unexpected L3 messages payload (len={}, roles={:?})",
        entries.len(),
        entries.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>()
    ))
}

fn verify_l3_outcome(stats: &MockStats, st: &L3State) -> Result<(), String> {
    if stats.total_requests < 2 || stats.sse_responses < 2 {
        return Err(format!("expected >= 2 SSE turns, got {:?}", stats));
    }
    if st.turn1_seen == 0 || st.turn2_seen == 0 || !st.turn2_history_verified {
        return Err(format!("L3 state incomplete: {:?}", st));
    }
    Ok(())
}

pub fn run_l3(workdir_override: Option<PathBuf>, pi_bin: &str) -> Result<(), String> {
    let guard = WorkdirGuard::create(workdir_override, "pi-l3")?;
    let home_dir = guard.home_dir();
    let work_dir = guard.work_dir();

    let l3_state = Arc::new(Mutex::new(L3State::default()));
    let state_cb = Arc::clone(&l3_state);
    let server = MockServer::start(API_KEY, move |req| handle_l3_request(req, &state_cb))?;
    let base_url = format!("http://127.0.0.1:{}", server.port());

    let mut cmd = configure_offline_pi_cmd(pi_bin, &home_dir, &work_dir, &base_url, API_KEY)?;
    cmd.envs([("TERM", "xterm-256color"), ("COLORTERM", "truecolor")]);

    let mut pty = PtySession::spawn(cmd, INITIAL_ROWS, INITIAL_COLS)?;

    // Wait for Pi TUI header/prompt to render.
    pty.wait_until("PI_TUI_READY", Duration::from_secs(180), |s| {
        s.contains("mock-claude") || s.contains("pi v") || s.contains("Type a message") || s.contains("❯") || s.contains(">")
    })?;

    // Turn 1
    let off_t1 = pty.plain_len();
    pty.write_all(PROMPT_1.as_bytes())?;
    pty.wait_until("TURN1_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_t1).contains(PROMPT_1)
    })?;
    pty.write_all(b"\r")?;
    pty.wait_until("TURN1_ACK", Duration::from_secs(90), |s| {
        slice_from_offset(s, off_t1).contains(TURN1_ACK)
    })?;

    // Resize PTY (TIOCSWINSZ + SIGWINCH)
    pty.resize(RESIZED_ROWS, RESIZED_COLS)?;

    // Turn 2
    let off_t2 = pty.plain_len();
    pty.write_all(PROMPT_2.as_bytes())?;
    pty.wait_until("TURN2_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_t2).contains(PROMPT_2)
    })?;
    pty.write_all(b"\r")?;
    pty.wait_until("TURN2_ACK", Duration::from_secs(90), |s| {
        slice_from_offset(s, off_t2).contains(TURN2_ACK)
    })?;

    // Clean exit via `/quit\r`
    let off_quit = pty.plain_len();
    pty.write_all(b"/quit")?;
    pty.wait_until("QUIT_CMD_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_quit).contains("/quit")
    })?;
    pty.write_all(b"\r")?;
    let status = pty.wait_exit(Duration::from_secs(60))?;
    let stats = server.shutdown()?;
    if !status.success() {
        return Err(format!("interactive pi exited with {status}"));
    }

    let st = l3_state
        .lock()
        .map_err(|_| "l3 state mutex poisoned".to_string())?
        .clone();
    verify_l3_outcome(&stats, &st)?;

    println!(
        "STARRY_PI_L3_PASSED requests={} sse={}",
        stats.total_requests, stats.sse_responses
    );
    Ok(())
}
