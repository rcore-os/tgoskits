use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::Mutex,
};

use super::{fs_search::*, git_tui::*, net_target::*, *};
use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, ToolCall, ToolResult},
};

fn req_with(tools: &[&str], results: Vec<ToolResult>) -> MockRequest {
    MockRequest {
        method: "POST".to_string(),
        path: "/v1/messages".to_string(),
        headers: BTreeMap::from([
            ("content-type".to_string(), "application/json".to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
        ]),
        body_json: Value::obj([("messages", Value::Array(Vec::new()))]),
        model: "claude-sonnet".to_string(),
        stream: true,
        tools: tools.iter().map(|s| s.to_string()).collect(),
        tool_results: results,
    }
}

#[test]
fn d1_fs_handler_drives_write_read_edit_read_and_rejects_error() {
    let p = Path::new("/tmp/notes.txt");
    let tools = ["Write", "Read", "Edit"];

    assert!(matches!(
        handle_d1_fs(&req_with(&tools, vec![]), p),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Write"
    ));
    assert!(matches!(
        handle_d1_fs(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D1_WRITE_ID.into(),
                    content: "ok".into(),
                    is_error: false
                }]
            ),
            p
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Read"
    ));
    assert!(matches!(
        handle_d1_fs(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D1_READ1_ID.into(),
                    content: D1_INIT_CONTENT.into(),
                    is_error: false
                }]
            ),
            p
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Edit"
    ));
    assert!(matches!(
        handle_d1_fs(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D1_EDIT_ID.into(),
                    content: "edited".into(),
                    is_error: false
                }]
            ),
            p
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Read"
    ));
    assert!(matches!(
        handle_d1_fs(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D1_READ2_ID.into(),
                    content: D1_FINAL_CONTENT.into(),
                    is_error: false
                }]
            ),
            p
        ),
        MockResponse::Text(t) if t == D1_DONE
    ));
    assert!(matches!(
        handle_d1_fs(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D1_EDIT_ID.into(),
                    content: "failed".into(),
                    is_error: true
                }]
            ),
            p
        ),
        MockResponse::JsonError { status: 400, .. }
    ));
}

#[test]
fn d3_search_handler_validates_glob_grep_and_rg() {
    let w = Path::new("/tmp/work");
    let tools = ["Glob", "Grep", "Bash"];
    assert!(matches!(
        handle_d3_search(&req_with(&tools, vec![]), w),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Glob"
    ));
    assert!(matches!(
        handle_d3_search(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D3_GLOB_ID.into(),
                    content: "src/alpha.c\nsrc/beta.c\ndocs/readme.md".into(),
                    is_error: false
                }]
            ),
            w
        ),
        MockResponse::JsonError { status: 400, .. }
    ));
    assert!(matches!(
        handle_d3_search(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D3_GLOB_ID.into(),
                    content: "src/alpha.c\nsrc/beta.c".into(),
                    is_error: false
                }]
            ),
            w
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Grep"
    ));
    assert!(matches!(
        handle_d3_search(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D3_GREP_ID.into(),
                    content: format!("src/beta.c:2:{D3_NEEDLE}"),
                    is_error: false
                }]
            ),
            w
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Bash"
    ));
    assert!(matches!(
        handle_d3_search(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D3_RG_ID.into(),
                    content: format!("beta.c:2:const char *TAG = \"{D3_NEEDLE}\";"),
                    is_error: false
                }]
            ),
            w
        ),
        MockResponse::Text(t) if t == D3_DONE
    ));
}

#[test]
fn d5_loopback_http_target_serves_health_and_echo_and_tracks_hits() {
    let srv = LoopbackHttpTarget::start().expect("start target");
    let port = srv.port();

    let mut c1 = TcpStream::connect(("127.0.0.1", port)).expect("connect GET");
    c1.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("send GET");
    let mut r1 = String::new();
    c1.read_to_string(&mut r1).expect("read GET");
    assert!(
        r1.contains("200 OK") && r1.contains(D5_HEALTH_TOKEN),
        "{r1}"
    );

    let mut c2 = TcpStream::connect(("127.0.0.1", port)).expect("connect POST");
    let post = format!(
        "POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Starry-L4: ok\r\nContent-Length: \
         {}\r\nConnection: close\r\n\r\n{D5_POST_PAYLOAD}",
        D5_POST_PAYLOAD.len()
    );
    c2.write_all(post.as_bytes()).expect("send POST");
    let mut r2 = String::new();
    c2.read_to_string(&mut r2).expect("read POST");
    assert!(
        r2.contains("200 OK") && r2.contains(&format!("ECHO:{D5_POST_PAYLOAD}")),
        "{r2}"
    );

    let st = srv.shutdown().expect("shutdown target");
    assert_eq!(
        st,
        HttpTargetStats {
            get_hits: 1,
            post_hits: 1,
            post_header_ok: true,
            post_body_ok: true,
        }
    );
}

#[test]
fn d4_git_handler_drives_full_git_lifecycle() {
    let w = Path::new("/tmp/repo");
    let f = Path::new("/tmp/repo/repo.txt");
    let tools = ["Write", "Read", "Edit", "Bash"];
    assert!(matches!(
        handle_d4_git(&req_with(&tools, vec![]), w, f),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Write"
    ));
    assert!(matches!(
        handle_d4_git(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D4_WRITE_ID.into(),
                    content: "ok".into(),
                    is_error: false
                }]
            ),
            w,
            f
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Bash"
    ));
    assert!(matches!(
        handle_d4_git(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D4_GIT_INIT_ID.into(),
                    content: "committed".into(),
                    is_error: false
                }]
            ),
            w,
            f
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Read"
    ));
    assert!(matches!(
        handle_d4_git(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D4_READ_ID.into(),
                    content: "version=1\n".into(),
                    is_error: false
                }]
            ),
            w,
            f
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Edit"
    ));
    assert!(matches!(
        handle_d4_git(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D4_EDIT_ID.into(),
                    content: "edited".into(),
                    is_error: false
                }]
            ),
            w,
            f
        ),
        MockResponse::ToolUse(ToolCall { name, .. }) if name == "Bash"
    ));
    assert!(matches!(
        handle_d4_git(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D4_GIT_FINISH_ID.into(),
                    content: "-version=1\n+version=2\nfeat: v2\ninit: v1\nCLEAN_OK\n".into(),
                    is_error: false
                }]
            ),
            w,
            f
        ),
        MockResponse::Text(t) if t == D4_DONE
    ));
}

#[test]
fn d5_net_handler_drives_get_and_post_and_rejects_mismatch() {
    let tools = ["Bash"];
    assert!(matches!(
        handle_d5_net(&req_with(&tools, vec![]), 18080),
        MockResponse::ToolUse(ToolCall { id, .. }) if id == D5_GET_ID
    ));
    assert!(matches!(
        handle_d5_net(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D5_GET_ID.into(),
                    content: format!("{{\"token\":\"{D5_HEALTH_TOKEN}\"}}"),
                    is_error: false
                }]
            ),
            18080
        ),
        MockResponse::ToolUse(ToolCall { id, .. }) if id == D5_POST_ID
    ));
    assert!(matches!(
        handle_d5_net(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D5_POST_ID.into(),
                    content: format!("ECHO:{D5_POST_PAYLOAD}"),
                    is_error: false
                }]
            ),
            18080
        ),
        MockResponse::Text(t) if t == D5_DONE
    ));
    assert!(matches!(
        handle_d5_net(
            &req_with(
                &tools,
                vec![ToolResult {
                    tool_use_id: D5_POST_ID.into(),
                    content: "wrong body".into(),
                    is_error: false
                }]
            ),
            18080
        ),
        MockResponse::JsonError { status: 400, .. }
    ));
}

#[test]
fn one_line_sanitizes_pipes_newlines_and_truncates_utf8_safely() {
    assert_eq!(one_line("a|b\nc\rd"), "a b c d");
    let long_utf8 = "─".repeat(120);
    let clipped = one_line(&long_utf8);
    assert!(clipped.ends_with("..."));
    assert!(clipped.len() <= 243);
}

#[test]
fn d5_loopback_http_target_shuts_down_promptly_when_idle() {
    let srv = LoopbackHttpTarget::start().expect("start idle target");
    let st = srv.shutdown().expect("shutdown idle target");
    assert_eq!(st, HttpTargetStats::default());
}

#[test]
fn d5_handle_target_conn_ignores_poisoned_stats_lock_without_panicking() {
    let stats = Mutex::new(HttpTargetStats::default());
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = stats.lock().expect("lock before poison");
        panic!("intentional poison");
    }));
    assert!(stats.is_poisoned());

    for raw_req in [
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n".to_string(),
        format!(
            "POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Starry-L4: ok\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{D5_POST_PAYLOAD}",
            D5_POST_PAYLOAD.len()
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test pair");
        let addr = listener.local_addr().expect("local addr");
        let mut client = TcpStream::connect(addr).expect("connect test pair");
        let (server_stream, _) = listener.accept().expect("accept test pair");
        client.write_all(raw_req.as_bytes()).expect("write req");
        drop(client);
        handle_target_conn(server_stream, &stats);
    }
}

#[test]
fn run_l4_propagates_dimension_failures_and_cleans_up_workdir() {
    let tmp = crate::workdir::WorkdirGuard::create(None, "l4-neg-parent")
        .expect("create negative-test parent dir");
    let suite_dir = tmp.work_dir().join("suite_run");
    let missing_bin = tmp.work_dir().join("missing-claude-bin");
    let missing_str = missing_bin
        .to_str()
        .expect("missing binary path must be UTF-8");

    let err = super::run_l4(Some(suite_dir.clone()), missing_str)
        .expect_err("run_l4 must fail when claude binary is missing");
    for dim in [
        "D1_FS",
        "D2_SHELL",
        "D3_SEARCH",
        "D4_GIT",
        "D5_NET",
        "D6_TUI",
    ] {
        assert!(
            err.contains(dim),
            "expected failed dimension {dim} in error: {err}"
        );
    }
    assert!(
        !suite_dir.exists(),
        "suite workdir {} must be removed on failure",
        suite_dir.display()
    );
}
