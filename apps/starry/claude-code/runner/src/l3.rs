//! Level 3 interactive PTY TUI multi-turn scenario:
//! Launch interactive `claude` (no `-p`) on a real PTY -> Turn 1 -> `TIOCSWINSZ` + `SIGWINCH`
//! redraw verification -> Turn 2 (multi-turn history assertion) -> `Ctrl-C` draft clear &
//! keep-alive -> `/exit` clean exit.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, MockStats},
    pty::{PtySession, QuerySummary, has_exact_rule_width, slice_from_offset},
    workdir::WorkdirGuard,
};

const API_KEY: &str = "sk-ant-test-dummy";
const PROMPT_1: &str = "L3_PROMPT_1";
const PROMPT_2: &str = "L3_PROMPT_2";
const TURN1_ACK: &str = "L3_TURN1_ACK";
const TURN2_ACK: &str = "L3_TURN2_ACK";
const DRAFT_CANCEL: &str = "L3_DRAFT_CANCEL";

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
    if req.method != "POST" || req.path != "/v1/messages" {
        return MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        };
    }
    if !req.stream {
        return bad_req("expected stream=true");
    }
    if req.headers.get("anthropic-version").map(String::as_str) != Some("2023-06-01") {
        return bad_req("missing or invalid anthropic-version header");
    }
    if req.tools.is_empty() {
        return bad_req("expected non-empty tools list");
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
        .rposition(|(r, t)| r == "user" && t.contains(PROMPT_2));

    let Ok(mut st) = state.lock() else {
        return bad_req("l3 state mutex poisoned");
    };
    if let (Some(p1_idx), Some(a1_idx), Some(p2_idx)) =
        (user_has_p1, assistant_has_ack1, user_has_p2)
    {
        if !(p1_idx < a1_idx && a1_idx < p2_idx) {
            return bad_req(format!(
                "invalid multi-turn message ordering: p1={p1_idx} a1={a1_idx} p2={p2_idx}"
            ));
        }
        if st.turn2_seen > 0 {
            return bad_req("unexpected extra turn after turn 2");
        }
        st.turn2_seen += 1;
        st.turn2_history_verified = true;
        return MockResponse::Text(TURN2_ACK.to_string());
    }

    if user_has_p1.is_some() && assistant_has_ack1.is_none() && user_has_p2.is_none() {
        if st.turn1_seen > 0 {
            return bad_req("unexpected duplicate turn 1 request");
        }
        st.turn1_seen += 1;
        return MockResponse::Text(TURN1_ACK.to_string());
    }

    bad_req(format!(
        "unexpected L3 messages payload (len={}, roles={:?})",
        entries.len(),
        entries.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>()
    ))
}

fn seed_offline_tui_config(home_dir: &Path, work_dir: &Path) -> Result<(), String> {
    let claude_dir = home_dir.join(".claude");
    fs::create_dir_all(&claude_dir).map_err(|e| format!("create {}: {e}", claude_dir.display()))?;

    let mut work_obj = BTreeMap::new();
    work_obj.insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));
    work_obj.insert("allowedTools".to_string(), Value::Array(Vec::new()));

    let mut projects = BTreeMap::new();
    projects.insert(
        work_dir.to_string_lossy().into_owned(),
        Value::Object(work_obj),
    );

    let mut api_key_resp = BTreeMap::new();
    api_key_resp.insert(
        "approved".to_string(),
        Value::Array(vec![Value::String(API_KEY.to_string())]),
    );
    api_key_resp.insert("rejected".to_string(), Value::Array(Vec::new()));

    let mut root = BTreeMap::new();
    root.insert("hasCompletedOnboarding".to_string(), Value::Bool(true));
    root.insert("theme".to_string(), Value::String("dark".to_string()));
    root.insert("numStartups".to_string(), Value::Number("1".to_string()));
    root.insert(
        "bypassPermissionsModeAccepted".to_string(),
        Value::Bool(true),
    );
    root.insert(
        "customApiKeyResponses".to_string(),
        Value::Object(api_key_resp),
    );
    root.insert("projects".to_string(), Value::Object(projects));

    let claude_json = home_dir.join(".claude.json");
    fs::write(&claude_json, Value::Object(root).to_json_string())
        .map_err(|e| format!("write {}: {e}", claude_json.display()))?;

    let settings_json = claude_dir.join("settings.json");
    fs::write(
        &settings_json,
        "{\"skipDangerousModePermissionPrompt\":true}\n",
    )
    .map_err(|e| format!("write {}: {e}", settings_json.display()))?;

    Ok(())
}

/// Runs the Level 3 interactive PTY TUI multi-turn verification scenario.
pub fn run_l3(workdir_override: Option<PathBuf>, claude_bin: &str) -> Result<(), String> {
    let guard = WorkdirGuard::create(workdir_override, "claude-l3")?;
    let home_dir = guard.home_dir();
    let work_dir = guard.work_dir();
    println!("L3 workdir: {}", guard.root().display());
    seed_offline_tui_config(&home_dir, &work_dir)?;

    let l3_state = Arc::new(Mutex::new(L3State::default()));
    let state_cb = Arc::clone(&l3_state);
    let server = MockServer::start(API_KEY, move |req| handle_l3_request(req, &state_cb))?;
    let base_url = format!("http://127.0.0.1:{}", server.port());
    let path_env =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin:/sbin".into());

    let mut cmd = Command::new(claude_bin);
    cmd.current_dir(&work_dir);
    for key in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "ANTHROPIC_AUTH_TOKEN",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("HOME", &home_dir)
        .envs([
            ("PATH", path_env.as_str()),
            ("SHELL", "/bin/bash"),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("NO_PROXY", "127.0.0.1,localhost"),
            ("no_proxy", "127.0.0.1,localhost"),
            ("ANTHROPIC_BASE_URL", &base_url),
            ("ANTHROPIC_API_KEY", API_KEY),
            ("DISABLE_AUTOUPDATER", "1"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("DISABLE_TELEMETRY", "1"),
            ("DISABLE_ERROR_REPORTING", "1"),
            ("IS_SANDBOX", "1"),
        ])
        .args([
            "--permission-mode",
            "bypassPermissions",
            "--tools",
            "Bash,Read,Edit,Write,Glob,Grep,WebFetch",
        ]);

    let mut pty = PtySession::spawn(cmd, INITIAL_ROWS, INITIAL_COLS)?;

    // 1. Wait for interactive TUI prompt to finish initial render at 120 columns.
    // Under unaccelerated single-vCPU QEMU TCG, cold-starting the bundled JS runtime and Ink
    // TUI emits no PTY bytes until initial render completes, so leave headroom for slower hosts.
    pty.wait_until("PROMPT_READY", Duration::from_secs(180), |s| {
        has_exact_rule_width(s, INITIAL_COLS as usize)
            && (s.contains("bypass permissions") || s.contains("❯") || s.contains("Claude Code"))
    })?;

    // 2. Turn 1: type prompt, confirm echo in TUI input, submit with CR, verify reply render.
    let off_t1 = pty.plain_len();
    pty.write_all(PROMPT_1.as_bytes())?;
    pty.wait_until("TURN1_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_t1).contains(PROMPT_1)
    })?;
    pty.write_all(b"\r")?;
    pty.wait_until("TURN1_ACK", Duration::from_secs(90), |s| {
        slice_from_offset(s, off_t1).contains(TURN1_ACK)
    })?;

    // 3. SIGWINCH resize (120x40 -> 100x30): assert Ink re-renders horizontal rule at 100 cols.
    let off_resize = pty.plain_len();
    pty.resize(RESIZED_ROWS, RESIZED_COLS)?;
    pty.wait_until("SIGWINCH_REDRAW_100", Duration::from_secs(60), |s| {
        has_exact_rule_width(slice_from_offset(s, off_resize), RESIZED_COLS as usize)
    })?;

    // 4. Turn 2: verify multi-turn context history on Mock + rendered reply in TUI.
    let off_t2 = pty.plain_len();
    pty.write_all(PROMPT_2.as_bytes())?;
    pty.wait_until("TURN2_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_t2).contains(PROMPT_2)
    })?;
    pty.write_all(b"\r")?;
    pty.wait_until("TURN2_ACK", Duration::from_secs(90), |s| {
        slice_from_offset(s, off_t2).contains(TURN2_ACK)
    })?;

    // 5. Ctrl-C clears draft input while keeping interactive session alive.
    let off_draft = pty.plain_len();
    pty.write_all(DRAFT_CANCEL.as_bytes())?;
    pty.wait_until("DRAFT_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_draft).contains(DRAFT_CANCEL)
    })?;
    let off_ctrlc = pty.plain_len();
    pty.write_all(b"\x03")?;
    pty.wait_until("CTRL_C_REDRAW", Duration::from_secs(30), |s| {
        s.len() > off_ctrlc
    })?;
    if !pty.is_alive()? {
        return Err("claude exited unexpectedly after single Ctrl-C clearing draft".to_string());
    }

    // 6. Send `/exit\r` and assert clean exit status 0.
    // (Also proves Ctrl-C actually cleared DRAFT_CANCEL; otherwise `/exit` would become a
    // third prompt message rejected by the mock server.)
    let off_exit = pty.plain_len();
    pty.write_all(b"/exit")?;
    pty.wait_until("EXIT_CMD_ECHO", Duration::from_secs(30), |s| {
        slice_from_offset(s, off_exit).contains("/exit")
    })?;
    pty.write_all(b"\r")?;
    let status = pty.wait_exit(Duration::from_secs(60))?;
    let query_summary = pty.query_summary();
    let stats = server.shutdown()?;
    if !status.success() {
        return Err(format!("interactive claude exited with {status}"));
    }

    let st = l3_state
        .lock()
        .map_err(|_| "l3 state mutex poisoned".to_string())?
        .clone();
    verify_l3_outcome(&stats, &st, query_summary)?;

    println!(
        "L3_MOCK_STATS: total_requests={} sse_responses={} auth_verified={} turn1={} \
         turn2_hist={} pty_queries={}",
        stats.total_requests,
        stats.sse_responses,
        stats.auth_verified,
        st.turn1_seen == 1,
        st.turn2_history_verified,
        query_summary.answered
    );
    println!("STARRY_CLAUDE_CODE_L3_PASSED");
    Ok(())
}

/// Pinned `claude 2.1.331` deterministically probes Kitty keyboard (`ESC[?u`) and Primary DA1 (`ESC[c`).
const MIN_EXPECTED_PTY_QUERIES: usize = 2;

fn verify_l3_outcome(stats: &MockStats, st: &L3State, queries: QuerySummary) -> Result<(), String> {
    if (
        stats.total_requests,
        stats.sse_responses,
        stats.auth_verified,
        stats.tool_errors_received,
        st.turn1_seen,
        st.turn2_seen,
        st.turn2_history_verified,
    ) != (2, 2, 2, 0, 1, 1, true)
    {
        return Err(format!("L3 stats mismatch: stats={stats:?} state={st:?}"));
    }
    if queries.answered < MIN_EXPECTED_PTY_QUERIES
        || !queries.has_primary_da1()
        || !queries.has_kitty_keyboard()
    {
        return Err(format!(
            "L3 terminal query responder check failed: expected >= {MIN_EXPECTED_PTY_QUERIES} \
             answered queries including Primary DA1 (`ESC[c`) and Kitty keyboard (`ESC[?u`), got \
             {queries:?}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_req(messages_json: &str) -> MockRequest {
        let body = Value::parse(&format!(
            "{{\"model\":\"claude-sonnet\",\"stream\":true,\"tools\":[{{\"name\":\"Bash\"}}],\"\
             messages\":{messages_json}}}"
        ))
        .expect("parse mock json");
        MockRequest {
            method: "POST".to_string(),
            path: "/v1/messages".to_string(),
            headers: BTreeMap::from([("anthropic-version".to_string(), "2023-06-01".to_string())]),
            body_json: body,
            model: "claude-sonnet".to_string(),
            stream: true,
            tools: vec!["Bash".to_string()],
            tool_results: Vec::new(),
        }
    }

    #[test]
    fn handles_two_turn_history_with_trailing_system_block() {
        let st = Mutex::new(L3State::default());

        // Turn 1 mimics Claude 2.1.331 interactive payload: ["user", "system"]
        let r1 = make_req(
            "[{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"<system-reminder>x</\
             system-reminder>\"},{\"type\":\"text\",\"text\":\"L3_PROMPT_1\"}]},{\"role\":\"\
             system\",\"content\":\"# Environment\"}]",
        );
        match handle_l3_request(&r1, &st) {
            MockResponse::Text(t) => assert_eq!(t, TURN1_ACK),
            other => panic!("unexpected turn 1 response: {other:?}"),
        }

        // Turn 2 carries full history: ["user", "system", "assistant", "user"]
        let r2 =
            make_req(
                "[{\"role\":\"user\",\"content\":\"L3_PROMPT_1\"},{\"role\":\"system\",\"content\"\
                 :\"# Environment\"},{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"\
                 text\":\"L3_TURN1_ACK\"}]},{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"\
                 text\":\"L3_PROMPT_2\"}]}]",
            );
        match handle_l3_request(&r2, &st) {
            MockResponse::Text(t) => assert_eq!(t, TURN2_ACK),
            other => panic!("unexpected turn 2 response: {other:?}"),
        }

        let snap = st.lock().unwrap().clone();
        assert_eq!(
            snap,
            L3State {
                turn1_seen: 1,
                turn2_seen: 1,
                turn2_history_verified: true,
            }
        );

        // Unexpected 3rd request must be rejected.
        let r3 = make_req("[{\"role\":\"user\",\"content\":\"L3_DRAFT_CANCEL/exit\"}]");
        assert!(matches!(
            handle_l3_request(&r3, &st),
            MockResponse::JsonError { status: 400, .. }
        ));
    }

    #[test]
    fn rejects_turn2_missing_prior_assistant_history() {
        let st = Mutex::new(L3State::default());
        let r_bad = make_req("[{\"role\":\"user\",\"content\":\"L3_PROMPT_2\"}]");
        assert!(matches!(
            handle_l3_request(&r_bad, &st),
            MockResponse::JsonError { status: 400, .. }
        ));
    }

    #[test]
    fn verify_l3_outcome_rejects_missing_or_partial_terminal_query_replies() {
        use crate::pty::QueryResponder;

        let stats = MockStats {
            total_requests: 2,
            sse_responses: 2,
            auth_verified: 2,
            tool_calls_emitted: 0,
            tool_results_received: 0,
            tool_errors_received: 0,
        };
        let st = L3State {
            turn1_seen: 1,
            turn2_seen: 1,
            turn2_history_verified: true,
        };

        // Broken responder answering 0 queries must fail even if both HTTP turns succeeded.
        assert!(verify_l3_outcome(&stats, &st, QuerySummary::default()).is_err());

        // Partial responder answering only DA1 (missing Kitty keyboard query) must fail.
        let mut partial = QueryResponder::default();
        partial.feed(b"\x1b[c");
        assert!(verify_l3_outcome(&stats, &st, partial.summary()).is_err());

        // Responder answering unrelated CPR queries without DA1 + Kitty keyboard must fail.
        let mut wrong_kinds = QueryResponder::default();
        wrong_kinds.feed(b"\x1b[6n\x1b[6n");
        assert!(verify_l3_outcome(&stats, &st, wrong_kinds.summary()).is_err());

        // Pinned claude 2.1.331 startup query burst (`ESC[?u` + `ESC[c`) must pass.
        let mut ok_resp = QueryResponder::default();
        ok_resp.feed(b"\x1b[>0q\x1b[?u\x1b]7501;?\x07\x1b[c");
        assert!(verify_l3_outcome(&stats, &st, ok_resp.summary()).is_ok());
    }
}
