//! Level 2 non-interactive single-task scenario (`Write` -> `Bash` -> `end_turn`).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, MockStats, ToolCall, ToolResult},
    workdir::{WorkdirGuard, configure_offline_claude_cmd, shell_quote},
};

const API_KEY: &str = "sk-ant-test-dummy";
const WRITE_TOOL_ID: &str = "toolu_l2_write_1";
const BASH_TOOL_ID: &str = "toolu_l2_bash_2";
const EXPECTED_HELLO_OK: &str = "CLAUDE_L2_HELLO_OK";
const EXPECTED_TASK_DONE: &str = "CLAUDE_L2_TASK_DONE";
const EXPECTED_HELLO_C: &str = "#include <stdio.h>\nint main(void) {\n    \
                                printf(\"CLAUDE_L2_HELLO_OK\\n\");\n    return 0;\n}\n";

fn bad_req(msg: impl Into<String>) -> MockResponse {
    MockResponse::JsonError {
        status: 400,
        message: msg.into(),
    }
}

fn find_result<'a>(results: &'a [ToolResult], id: &str) -> Option<&'a ToolResult> {
    results.iter().rfind(|item| item.tool_use_id == id)
}

fn handle_l2_request(req: &MockRequest, hello_c: &Path, hello_bin: &Path) -> MockResponse {
    if req.method != "POST" || req.path != "/v1/messages" {
        return MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        };
    }
    if req.headers.get("anthropic-version").map(String::as_str) != Some("2023-06-01") {
        return bad_req("missing or invalid anthropic-version header");
    }
    if !req.stream {
        return bad_req("expected stream=true");
    }
    if req
        .body_json
        .get("messages")
        .and_then(Value::as_array)
        .is_none()
    {
        return bad_req("missing messages array");
    }
    for required in ["Write", "Bash"] {
        if !req.tools.iter().any(|t| t == required) {
            return bad_req(format!("missing required tool '{required}' in request"));
        }
    }

    match (
        find_result(&req.tool_results, WRITE_TOOL_ID),
        find_result(&req.tool_results, BASH_TOOL_ID),
    ) {
        (None, None) => {
            if !req.tool_results.is_empty() {
                return bad_req(format!("unexpected tool_results: {:?}", req.tool_results));
            }
            MockResponse::ToolUse(ToolCall {
                id: WRITE_TOOL_ID.to_string(),
                name: "Write".to_string(),
                input: Value::obj([
                    (
                        "file_path",
                        Value::String(hello_c.to_string_lossy().into_owned()),
                    ),
                    ("content", Value::String(EXPECTED_HELLO_C.to_string())),
                ]),
            })
        }
        (Some(write_res), None) => {
            if write_res.is_error {
                return bad_req(format!(
                    "Write tool reported error: {}",
                    write_res.content.trim()
                ));
            }
            let cmd = format!(
                "gcc -Wall -Wextra -Werror {} -o {} && {}",
                shell_quote(hello_c),
                shell_quote(hello_bin),
                shell_quote(hello_bin)
            );
            MockResponse::ToolUse(ToolCall {
                id: BASH_TOOL_ID.to_string(),
                name: "Bash".to_string(),
                input: Value::obj([("command", Value::String(cmd))]),
            })
        }
        (Some(write_res), Some(bash_res)) => {
            if write_res.is_error {
                return bad_req(format!(
                    "Write tool reported error: {}",
                    write_res.content.trim()
                ));
            }
            if bash_res.is_error {
                return bad_req(format!(
                    "Bash tool reported error: {}",
                    bash_res.content.trim()
                ));
            }
            if !bash_res.content.contains(EXPECTED_HELLO_OK) {
                return bad_req(format!(
                    "Bash tool_result missing '{EXPECTED_HELLO_OK}': {:?}",
                    bash_res.content
                ));
            }
            MockResponse::Text(format!("{EXPECTED_TASK_DONE}: {EXPECTED_HELLO_OK}"))
        }
        (None, Some(_)) => bad_req("received Bash tool_result without prior Write tool_result"),
    }
}

fn verify_disk_artifacts(hello_c: &Path, hello_bin: &Path) -> Result<(), String> {
    let source =
        fs::read_to_string(hello_c).map_err(|e| format!("read {}: {e}", hello_c.display()))?;
    if source != EXPECTED_HELLO_C {
        return Err(format!(
            "{} content mismatch:\nexpected: {EXPECTED_HELLO_C:?}\nactual:   {source:?}",
            hello_c.display()
        ));
    }
    if !hello_bin.is_file() {
        return Err(format!("compiled binary missing: {}", hello_bin.display()));
    }
    let out = Command::new(hello_bin)
        .output()
        .map_err(|e| format!("exec {}: {e}", hello_bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} exited with {}",
            hello_bin.display(),
            out.status
        ));
    }
    let bin_stdout = String::from_utf8_lossy(&out.stdout);
    if bin_stdout != format!("{EXPECTED_HELLO_OK}\n") {
        return Err(format!("binary output mismatch: {bin_stdout:?}"));
    }
    Ok(())
}

/// Runs the Level 2 non-interactive 3-turn task (`Write` -> `Bash` -> `end_turn`) and
/// returns verified `MockStats` without printing the L2 pass banner (reused by L4 `D2_SHELL`).
pub fn run_l2_checked(
    workdir_override: Option<PathBuf>,
    claude_bin: &str,
) -> Result<MockStats, String> {
    let guard = WorkdirGuard::create(workdir_override, "claude-l2")?;
    let work_dir = guard.work_dir();
    let (hello_c, hello_bin) = (work_dir.join("hello.c"), work_dir.join("hello"));
    let (c_mock, bin_mock) = (hello_c.clone(), hello_bin.clone());
    let server = MockServer::start(API_KEY, move |req| {
        handle_l2_request(req, &c_mock, &bin_mock)
    })?;
    let base_url = format!("http://127.0.0.1:{}", server.port());
    let prompt = format!(
        "Write a C program hello.c in {}, compile it with gcc, run it, and report the output.",
        work_dir.display()
    );

    let mut cmd =
        configure_offline_claude_cmd(claude_bin, &guard.home_dir(), &work_dir, &base_url, API_KEY);
    let output = cmd
        .args([
            "--tools",
            "Bash,Read,Edit,Write,Glob,Grep,WebFetch",
            "-p",
            "--permission-mode",
            "bypassPermissions",
            &prompt,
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
    if !stdout.contains(EXPECTED_TASK_DONE) {
        return Err(format!(
            "stdout missing '{EXPECTED_TASK_DONE}':\n{stdout}\nstderr:\n{stderr}"
        ));
    }

    verify_disk_artifacts(&hello_c, &hello_bin)?;
    let s = stats_res?;
    if (
        s.total_requests,
        s.sse_responses,
        s.auth_verified,
        s.tool_calls_emitted,
        s.tool_results_received,
        s.tool_errors_received,
    ) != (3, 3, 3, 2, 2, 0)
    {
        return Err(format!("L2 MockStats mismatch: {s:?}"));
    }
    Ok(s)
}

/// CLI entrypoint for `claude-code-runner l2`.
pub fn run_l2(workdir_override: Option<PathBuf>, claude_bin: &str) -> Result<(), String> {
    let s = run_l2_checked(workdir_override, claude_bin)?;
    println!(
        "L2_MOCK_STATS: total_requests={} sse_responses={} auth_verified={} tool_calls_emitted={} \
         tool_results_received={} tool_errors_received={}",
        s.total_requests,
        s.sse_responses,
        s.auth_verified,
        s.tool_calls_emitted,
        s.tool_results_received,
        s.tool_errors_received
    );
    println!("STARRY_CLAUDE_CODE_L2_PASSED");
    Ok(())
}
