//! Level 4 six-dimension cross-platform automated verification suite (`l4`).
//!
//! Runs the exact same source and assertions on Standard Linux (golden oracle) and StarryOS:
//! - D1_FS:     File write/read/edit/read (`Write` -> `Read` -> `Edit` -> `Read`) + disk check
//! - D2_SHELL:  Shell execution & C compilation (`Write` -> `Bash` gcc + run) via `l2::run_l2_checked`
//! - D3_SEARCH: Code search (`Glob` -> `Grep` -> `Bash` `rg -n`) on seeded multi-dir tree
//! - D4_GIT:    Real `git` workflow (`Write` -> `git init/add/commit` -> `Read` -> `Edit` -> `git diff/commit/log/status`)
//! - D5_NET:    Guest loopback HTTP/1.1 (`127.0.0.1:0` GET `/health` & POST `/echo`) via `Bash` `curl`
//! - D6_TUI:    Real PTY interactive TUI (`TIOCSWINSZ` `SIGWINCH`, multi-turn, `Ctrl-C`, `/exit`) via `l3::run_l3_checked`

mod fs_search;
mod git_tui;
mod net_target;
#[cfg(test)]
mod tests;

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, MockStats, ToolResult},
    workdir::{WorkdirGuard, configure_offline_claude_cmd},
};

const API_KEY: &str = "sk-ant-test-dummy";

struct DimResult {
    id: &'static str,
    name: &'static str,
    passed: bool,
    elapsed_ms: u128,
    requests: usize,
    tool_calls: usize,
    tool_results: usize,
    tool_errors: usize,
    detail: String,
}

fn bad_req(msg: impl Into<String>) -> MockResponse {
    MockResponse::JsonError {
        status: 400,
        message: msg.into(),
    }
}

fn find_result<'a>(results: &'a [ToolResult], id: &str) -> Option<&'a ToolResult> {
    results.iter().rfind(|item| item.tool_use_id == id)
}

fn check_common_req(req: &MockRequest, required_tools: &[&str]) -> Option<MockResponse> {
    if req.method != "POST" || req.path != "/v1/messages" {
        return Some(MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        });
    }
    if !req.stream {
        return Some(bad_req("expected stream=true"));
    }
    if req.headers.get("anthropic-version").map(String::as_str) != Some("2023-06-01") {
        return Some(bad_req("missing or invalid anthropic-version header"));
    }
    if !req
        .headers
        .get("content-type")
        .is_some_and(|v| v.to_ascii_lowercase().contains("application/json"))
    {
        return Some(bad_req("expected application/json content-type header"));
    }
    if req
        .body_json
        .get("messages")
        .and_then(Value::as_array)
        .is_none()
    {
        return Some(bad_req("missing messages array"));
    }
    for &tool in required_tools {
        if !req.tools.iter().any(|t| t == tool) {
            return Some(bad_req(format!("missing required tool '{tool}'")));
        }
    }
    None
}

fn run_print_session<F>(
    guard: &WorkdirGuard,
    claude_bin: &str,
    prompt: &str,
    expected_done: &str,
    expected_stats: (usize, usize, usize, usize, usize, usize),
    handler: F,
) -> Result<MockStats, String>
where
    F: FnMut(&MockRequest) -> MockResponse + Send + 'static,
{
    let server = MockServer::start(API_KEY, handler)?;
    let base_url = format!("http://127.0.0.1:{}", server.port());
    let mut cmd = configure_offline_claude_cmd(
        claude_bin,
        &guard.home_dir(),
        &guard.work_dir(),
        &base_url,
        API_KEY,
    );
    let output = cmd
        .args([
            "--tools",
            "Bash,Read,Edit,Write,Glob,Grep,WebFetch",
            "-p",
            "--permission-mode",
            "bypassPermissions",
            prompt,
        ])
        .output()
        .map_err(|e| format!("launch {claude_bin}: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stats_res = server.shutdown();
    if !output.status.success() {
        return Err(format!(
            "claude exited {}\nstdout:\n{stdout}\nstderr:\n{stderr}\nmock={stats_res:?}",
            output.status
        ));
    }
    if !stdout.contains(expected_done) {
        return Err(format!(
            "stdout missing '{expected_done}':\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    let s = stats_res?;
    if (
        s.total_requests,
        s.sse_responses,
        s.auth_verified,
        s.tool_calls_emitted,
        s.tool_results_received,
        s.tool_errors_received,
    ) != expected_stats
    {
        return Err(format!(
            "MockStats mismatch: expected={expected_stats:?} actual={s:?}"
        ));
    }
    Ok(s)
}

fn to_dim_result(
    id: &'static str,
    name: &'static str,
    elapsed: Duration,
    res: Result<MockStats, String>,
    ok_detail: &str,
) -> DimResult {
    match res {
        Ok(s) => DimResult {
            id,
            name,
            passed: true,
            elapsed_ms: elapsed.as_millis(),
            requests: s.total_requests,
            tool_calls: s.tool_calls_emitted,
            tool_results: s.tool_results_received,
            tool_errors: s.tool_errors_received,
            detail: ok_detail.to_string(),
        },
        Err(err) => DimResult {
            id,
            name,
            passed: false,
            elapsed_ms: elapsed.as_millis(),
            requests: 0,
            tool_calls: 0,
            tool_results: 0,
            tool_errors: 0,
            detail: one_line(&err),
        },
    }
}

fn one_line(s: &str) -> String {
    let collapsed: String = s
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '|' => ' ',
            other => other,
        })
        .collect();
    if collapsed.len() > 240 {
        let mut end = 240;
        while end > 0 && !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &collapsed[..end])
    } else {
        collapsed
    }
}

/// Runs all 6 Level 4 dimensions sequentially, prints the structured comparison matrix,
/// and returns `Ok(())` iff all 6 dimensions pass.
pub fn run_l4(workdir_override: Option<PathBuf>, claude_bin: &str) -> Result<(), String> {
    let suite_t0 = Instant::now();
    let suite_guard = WorkdirGuard::create(workdir_override, "claude-l4")?;
    let parent = suite_guard.work_dir();
    println!("L4 workdir: {}", suite_guard.root().display());

    let results = vec![
        fs_search::run_d1_fs(&parent, claude_bin),
        fs_search::run_d2_shell(&parent, claude_bin),
        fs_search::run_d3_search(&parent, claude_bin),
        git_tui::run_d4_git(&parent, claude_bin),
        net_target::run_d5_net(&parent, claude_bin),
        git_tui::run_d6_tui(&parent, claude_bin),
    ];

    println!("L4_MATRIX_HEADER: dim|name|status|elapsed_ms|reqs|tools|results|errors|detail");
    let mut passed = 0usize;
    let mut failed_ids = Vec::new();
    for r in &results {
        let status = if r.passed {
            passed += 1;
            "PASS"
        } else {
            failed_ids.push(r.id);
            "FAIL"
        };
        println!(
            "L4_MATRIX_ROW: {}|{}|{}|{}|{}|{}|{}|{}|{}",
            r.id,
            r.name,
            status,
            r.elapsed_ms,
            r.requests,
            r.tool_calls,
            r.tool_results,
            r.tool_errors,
            r.detail
        );
    }
    let total = results.len();
    let failed = total - passed;
    println!(
        "L4_SUMMARY: passed={passed}/{total} failed={failed} elapsed_ms={}",
        suite_t0.elapsed().as_millis()
    );

    if failed > 0 {
        return Err(format!("Level 4 suite failed dimensions: {failed_ids:?}"));
    }
    println!("STARRY_CLAUDE_CODE_L4_PASSED");
    Ok(())
}
