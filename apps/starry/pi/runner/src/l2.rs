//! Level 2 non-interactive single-task scenario (`write` -> `bash` -> `end_turn`).

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, MockStats, ToolCall, ToolResult},
    workdir::{WorkdirGuard, configure_offline_pi_cmd, shell_quote},
};

const API_KEY: &str = "sk-ant-test-dummy";
const WRITE_TOOL_ID: &str = "toolu_pi_l2_write_1";
const BASH_TOOL_ID: &str = "toolu_pi_l2_bash_2";
const EXPECTED_HELLO_OK: &str = "PI_L2_HELLO_OK";
const EXPECTED_TASK_DONE: &str = "PI_L2_TASK_DONE";
const EXPECTED_HELLO_JS: &str = "console.log(\"PI_L2_HELLO_OK\");\n";

fn bad_req(msg: impl Into<String>) -> MockResponse {
    MockResponse::JsonError {
        status: 400,
        message: msg.into(),
    }
}

fn find_result<'a>(results: &'a [ToolResult], id: &str) -> Option<&'a ToolResult> {
    results.iter().rfind(|item| item.tool_use_id == id)
}

fn handle_l2_request(req: &MockRequest, hello_js: &Path) -> MockResponse {
    if req.method != "POST" || (req.path != "/v1/messages" && req.path != "/messages") {
        return MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        };
    }
    if req
        .body_json
        .get("messages")
        .and_then(Value::as_array)
        .is_none()
    {
        return bad_req("missing messages array");
    }
    if !req.tools.iter().any(|t| t == "write") || !req.tools.iter().any(|t| t == "bash") {
        return bad_req(format!("missing write/bash in tools: {:?}", req.tools));
    }
    if req.tool_results.is_empty() {
        return MockResponse::ToolUse(ToolCall {
            id: WRITE_TOOL_ID.into(),
            name: "write".into(),
            input: Value::obj([
                ("path", hello_js.to_string_lossy().into_owned().into()),
                ("content", EXPECTED_HELLO_JS.into()),
            ]),
        });
    }
    match (
        find_result(&req.tool_results, WRITE_TOOL_ID),
        find_result(&req.tool_results, BASH_TOOL_ID),
    ) {
        (Some(wr), None) if !wr.is_error => MockResponse::ToolUse(ToolCall {
            id: BASH_TOOL_ID.into(),
            name: "bash".into(),
            input: Value::obj([(
                "command",
                format!("node {}", shell_quote(hello_js)).into(),
            )]),
        }),
        (Some(wr), Some(br))
            if !wr.is_error && !br.is_error && br.content.contains(EXPECTED_HELLO_OK) =>
        {
            MockResponse::Text(EXPECTED_TASK_DONE.into())
        }
        _ => bad_req(format!(
            "unexpected L2 tool_results: {:?}",
            req.tool_results
        )),
    }
}

fn verify_disk_artifacts(hello_js: &Path) -> Result<(), String> {
    let written =
        fs::read_to_string(hello_js).map_err(|e| format!("read {}: {e}", hello_js.display()))?;
    if written != EXPECTED_HELLO_JS {
        return Err(format!(
            "{} content mismatch: expected {:?}, got {:?}",
            hello_js.display(),
            EXPECTED_HELLO_JS,
            written
        ));
    }
    Ok(())
}

fn verify_stats(stats: &MockStats) -> Result<(), String> {
    if stats.total_requests < 3 {
        return Err(format!("expected >= 3 requests, got {}", stats.total_requests));
    }
    if stats.tool_calls_emitted < 2 {
        return Err(format!(
            "expected >= 2 tool_calls, got {}",
            stats.tool_calls_emitted
        ));
    }
    if stats.tool_results_received < 2 || stats.tool_errors_received != 0 {
        return Err(format!("unexpected tool stats: {:?}", stats));
    }
    Ok(())
}

pub fn run_l2(workdir: Option<PathBuf>, pi_bin: &str) -> Result<(), String> {
    let guard = WorkdirGuard::create(workdir, "/var/tmp/pi-l2")
        .or_else(|_| WorkdirGuard::create(None, "pi-l2"))?;
    let work_dir = guard.work_dir();
    let hello_js = work_dir.join("hello.js");

    let hello_js_handler = hello_js.clone();
    let server = MockServer::start(API_KEY, move |req| {
        handle_l2_request(req, &hello_js_handler)
    })?;

    let base_url = format!("http://127.0.0.1:{}", server.port());
    let mut cmd = configure_offline_pi_cmd(
        pi_bin,
        &guard.home_dir(),
        &work_dir,
        &base_url,
        API_KEY,
    )?;
    cmd.args(["-p", "Write hello.js and run it with node."]);

    let output = cmd
        .output()
        .map_err(|e| format!("spawn {pi_bin}: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stats = server.shutdown()?;

    if !output.status.success() {
        return Err(format!(
            "pi -p exited with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status.code()
        ));
    }
    if !stdout.contains(EXPECTED_TASK_DONE) {
        return Err(format!(
            "pi stdout missing '{EXPECTED_TASK_DONE}':\nstdout:\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    verify_disk_artifacts(&hello_js)?;
    verify_stats(&stats)?;

    println!("STARRY_PI_L2_PASSED requests={} tools={}", stats.total_requests, stats.tool_calls_emitted);
    Ok(())
}
