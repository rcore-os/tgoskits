//! Level 4 functional suite: write -> edit -> read -> search (rg) -> git status.

use std::{fs, path::Path, path::PathBuf};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, MockStats, ToolCall, ToolResult},
    workdir::{WorkdirGuard, configure_offline_pi_cmd, shell_quote},
};

const API_KEY: &str = "sk-ant-test-dummy";
const WRITE_ID: &str = "toolu_pi_l4_write";
const EDIT_ID: &str = "toolu_pi_l4_edit";
const READ_ID: &str = "toolu_pi_l4_read";
const RG_ID: &str = "toolu_pi_l4_rg";
const GIT_ID: &str = "toolu_pi_l4_git";

const INITIAL_TEXT: &str = "const token = 'PI_L4_INITIAL';\n";
const EDITED_TEXT: &str = "const token = 'PI_L4_EDITED_OK';\n";
const DONE_MARKER: &str = "PI_L4_SUITE_DONE";

fn bad_req(msg: impl Into<String>) -> MockResponse {
    MockResponse::JsonError {
        status: 400,
        message: msg.into(),
    }
}

fn find_result<'a>(results: &'a [ToolResult], id: &str) -> Option<&'a ToolResult> {
    results.iter().rfind(|item| item.tool_use_id == id)
}

fn handle_l4_request(req: &MockRequest, target_file: &Path, work_dir: &Path) -> MockResponse {
    if req.method != "POST" || (req.path != "/v1/messages" && req.path != "/messages") {
        return MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        };
    }

    let target_str = target_file.to_string_lossy().into_owned();
    if req.tool_results.is_empty() {
        return MockResponse::ToolUse(ToolCall {
            id: WRITE_ID.into(),
            name: "write".into(),
            input: Value::obj([("path", target_str.into()), ("content", INITIAL_TEXT.into())]),
        });
    }

    if let Some(wr) = find_result(&req.tool_results, WRITE_ID) {
        if wr.is_error {
            return bad_req(format!("write failed: {}", wr.content));
        }
    }

    if find_result(&req.tool_results, EDIT_ID).is_none() {
        return MockResponse::ToolUse(ToolCall {
            id: EDIT_ID.into(),
            name: "edit".into(),
            input: Value::obj([
                ("path", target_str.into()),
                (
                    "edits",
                    Value::Array(vec![Value::obj([
                        ("oldText", "PI_L4_INITIAL".into()),
                        ("newText", "PI_L4_EDITED_OK".into()),
                    ])]),
                ),
            ]),
        });
    }

    if let Some(er) = find_result(&req.tool_results, EDIT_ID) {
        if er.is_error {
            return bad_req(format!("edit failed: {}", er.content));
        }
    }

    if find_result(&req.tool_results, READ_ID).is_none() {
        return MockResponse::ToolUse(ToolCall {
            id: READ_ID.into(),
            name: "read".into(),
            input: Value::obj([("path", target_str.into())]),
        });
    }

    if let Some(rr) = find_result(&req.tool_results, READ_ID) {
        if rr.is_error || !rr.content.contains("PI_L4_EDITED_OK") {
            return bad_req(format!("read unexpected: {:?}", rr));
        }
    }

    if find_result(&req.tool_results, RG_ID).is_none() {
        return MockResponse::ToolUse(ToolCall {
            id: RG_ID.into(),
            name: "bash".into(),
            input: Value::obj([(
                "command",
                format!("rg -n PI_L4_EDITED_OK {}", shell_quote(work_dir)).into(),
            )]),
        });
    }

    if let Some(sr) = find_result(&req.tool_results, RG_ID) {
        if sr.is_error || !sr.content.contains("PI_L4_EDITED_OK") {
            return bad_req(format!("rg search unexpected: {:?}", sr));
        }
    }

    if find_result(&req.tool_results, GIT_ID).is_none() {
        return MockResponse::ToolUse(ToolCall {
            id: GIT_ID.into(),
            name: "bash".into(),
            input: Value::obj([(
                "command",
                format!(
                    "cd {} && git init -q && git status --short",
                    shell_quote(work_dir)
                )
                .into(),
            )]),
        });
    }

    if let Some(gr) = find_result(&req.tool_results, GIT_ID) {
        if gr.is_error || !gr.content.contains("app.js") {
            return bad_req(format!("git status unexpected: {:?}", gr));
        }
        return MockResponse::Text(DONE_MARKER.into());
    }

    bad_req("unreachable l4 state")
}

fn verify_stats(stats: &MockStats) -> Result<(), String> {
    if stats.total_requests < 6 || stats.tool_calls_emitted < 5 || stats.tool_errors_received != 0
    {
        return Err(format!("unexpected L4 stats: {:?}", stats));
    }
    Ok(())
}

pub fn run_l4(workdir: Option<PathBuf>, pi_bin: &str) -> Result<(), String> {
    let guard = WorkdirGuard::create(workdir, "pi-l4")?;
    let work_dir = guard.work_dir();
    let target_file = work_dir.join("app.js");

    let tf = target_file.clone();
    let wd = work_dir.clone();
    let server = MockServer::start(API_KEY, move |req| handle_l4_request(req, &tf, &wd))?;
    let base_url = format!("http://127.0.0.1:{}", server.port());

    let mut cmd =
        configure_offline_pi_cmd(pi_bin, &guard.home_dir(), &work_dir, &base_url, API_KEY)?;
    cmd.args(["-p", "Create, edit, read, search, and git-track app.js."]);

    let output = cmd
        .output()
        .map_err(|e| format!("spawn {pi_bin}: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stats = server.shutdown()?;

    if !output.status.success() {
        return Err(format!(
            "pi l4 exited with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status.code()
        ));
    }
    if !stdout.contains(DONE_MARKER) {
        return Err(format!("pi stdout missing {DONE_MARKER}:\n{stdout}"));
    }
    let disk = fs::read_to_string(&target_file)
        .map_err(|e| format!("read {}: {e}", target_file.display()))?;
    if disk != EDITED_TEXT {
        return Err(format!("disk content mismatch: {disk:?}"));
    }
    verify_stats(&stats)?;

    println!(
        "STARRY_PI_L4_PASSED requests={} tools={}",
        stats.total_requests, stats.tool_calls_emitted
    );
    Ok(())
}
