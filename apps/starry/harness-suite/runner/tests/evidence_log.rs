//! Evidence log: the mock records each request, reply, tool call and tool
//! result as plain `[mock]` lines — the report's evidence pointers.

use std::io::{Read, Write};
use std::net::TcpStream;

use harness_suite::mock::server::MockServer;
use harness_suite::protocol::{MockReply, ModelRequest, ToolCall, anthropic::AnthProtocol};

fn post(addr: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    let req = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         x-api-key: sk-mock\r\nanthropic-version: 2023-06-01\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn event_log_records_request_reply_tool_call_and_result() {
    let mut server = MockServer::start(
        Box::new(AnthProtocol),
        Box::new(|req: &ModelRequest| {
            if req.tool_results.is_empty() {
                MockReply::Tools(vec![ToolCall {
                    id: "tc_1".into(),
                    name: "write_file".into(),
                    input_json: r#"{"path":"a.txt","content":"hi"}"#.into(),
                }])
            } else {
                MockReply::Text("done".into())
            }
        }),
    )
    .unwrap();

    let addr = server.base_url().trim_start_matches("http://").to_string();

    // Round 0: plain user prompt; the mock asks for one tool call.
    let r0 = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"write please"}],"tools":[{"name":"write_file"}]}"#;
    let _ = post(&addr, r0);

    // Round 1: the harness reports the tool result back.
    let r1 = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"tc_1","content":"ok","is_error":false}]}],"tools":[{"name":"write_file"}]}"#;
    let _ = post(&addr, r1);

    let log = server.event_log();
    server.stop();

    let joined = log.join("\n");
    assert!(
        joined.contains("req#0 request"),
        "request line missing:\n{joined}"
    );
    assert!(joined.contains("req#0 reply"), "reply line missing:\n{joined}");
    assert!(
        joined.contains("tool_call") && joined.contains("write_file") && joined.contains("tc_1"),
        "tool_call line missing:\n{joined}"
    );
    assert!(
        joined.contains("req#1 request"),
        "second request line missing:\n{joined}"
    );
    assert!(
        joined.contains("tool_result") && joined.contains("tc_1"),
        "tool_result line missing:\n{joined}"
    );
    assert!(log.len() >= 5, "expected >=5 lines, got {}:\n{joined}", log.len());
}
