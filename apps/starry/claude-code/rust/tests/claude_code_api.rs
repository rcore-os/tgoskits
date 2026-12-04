//! Claude API layer: wire protocol, mock transport, SSE parsing, HTTP transport.
//!
//! Nothing here contacts the public network: HTTP tests serve fixed responses
//! from a loopback listener, and the mock API never opens a socket.
//!
//! Wire payloads are assembled from `serde_json` values and short string
//! fragments so the repository's `format_strings` rustfmt setting can never
//! re-wrap a long literal and silently change the bytes on the wire.

use std::{
    io::{Read, Write},
    net::TcpListener,
    time::Duration,
};

use claude_code::api::{
    AgentEvent, ChatRequest, ClaudeApi, StreamCallbacks,
    http::HttpApi,
    mock::{MockApi, MockReply},
    protocol::{ApiResponse, ContentBlock, Message, Role, ToolSpec},
    sse::SseParser,
};
use serde_json::{Value, json};

fn echo_request() -> ChatRequest {
    ChatRequest {
        system: "you are a test".into(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "hello".into(),
            }],
        }],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }],
        max_tokens: 1024,
    }
}

// --- protocol ---------------------------------------------------------------

#[test]
fn protocol_deserializes_anthropic_shaped_response() {
    let raw = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-test",
        "content": [
            {"type": "text", "text": "hi"},
            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}}
        ],
        "stop_reason": "tool_use"
    });
    let resp: ApiResponse = serde_json::from_value(raw).expect("response should parse");
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(resp.text(), "hi");
    let tools = resp.tool_uses();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "read_file");
    assert_eq!(tools[0].input["path"], "a.txt");
}

#[test]
fn protocol_roundtrips_message_with_tool_result() {
    let message = Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_1".into(),
            content: "file body".into(),
            is_error: false,
        }],
    };
    let encoded = serde_json::to_value(&message).expect("serialize");
    assert_eq!(encoded["content"][0]["type"], "tool_result");
    assert_eq!(encoded["content"][0]["tool_use_id"], "toolu_1");
    let decoded: Message = serde_json::from_value(encoded).expect("deserialize");
    assert_eq!(decoded, message);
}

#[test]
fn chat_request_serializes_tools_and_messages() {
    let request = echo_request();
    let encoded = serde_json::to_value(&request).expect("serialize");
    assert_eq!(encoded["messages"][0]["role"], "user");
    assert_eq!(encoded["tools"][0]["name"], "read_file");
    assert_eq!(encoded["max_tokens"], 1024);
}

// --- mock -------------------------------------------------------------------

#[test]
fn mock_scripted_replies_are_consumed_in_order() {
    let mut api = MockApi::scripted([
        MockReply::Text("first".into()),
        MockReply::Text("second".into()),
    ]);
    let request = echo_request();

    let first = api.complete(&request).expect("first reply");
    assert_eq!(first.text(), "first");
    let second = api.complete(&request).expect("second reply");
    assert_eq!(second.text(), "second");
}

#[test]
fn mock_script_exhaustion_returns_error() {
    let mut api = MockApi::scripted([MockReply::Text("only".into())]);
    let request = echo_request();
    let _ = api.complete(&request).expect("first reply");
    let err = api
        .complete(&request)
        .expect_err("exhausted script must fail");
    assert!(format!("{err:#}").contains("exhausted"));
}

#[test]
fn mock_failure_reply_surfaces_as_error() {
    let mut api = MockApi::scripted([MockReply::Failure("mock backend unavailable".into())]);
    let err = api
        .complete(&echo_request())
        .expect_err("failure reply must fail");
    assert!(format!("{err:#}").contains("mock backend unavailable"));
}

#[test]
fn mock_tool_use_reply_exposes_tool_blocks() {
    let mut api = MockApi::scripted([MockReply::ToolUse {
        id: "toolu_9".into(),
        name: "run_shell".into(),
        input: json!({"command": "echo hi"}),
    }]);
    let resp = api.complete(&echo_request()).expect("reply");
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
    let tools = resp.tool_uses();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].id, "toolu_9");
    assert_eq!(tools[0].input["command"], "echo hi");
}

#[test]
fn mock_fixed_text_never_exhausts() {
    let mut api = MockApi::fixed_text("MOCK_CLAUDE_RESPONSE");
    let request = echo_request();
    for _ in 0..3 {
        let resp = api.complete(&request).expect("fixed reply");
        assert_eq!(resp.text(), "MOCK_CLAUDE_RESPONSE");
    }
}

#[test]
fn mock_stream_emits_fixed_chunks_that_assemble_to_the_text() {
    let mut api = MockApi::fixed_text("abcdefghij");
    let request = echo_request();
    let mut seen: Vec<String> = Vec::new();
    let mut ticks = 0usize;
    let cancelled = std::cell::Cell::new(false);

    let mut callbacks = StreamCallbacks {
        on_event: &mut |event| match event {
            AgentEvent::Text(delta) => seen.push(delta),
            AgentEvent::Tick => ticks += 1,
        },
        cancelled: &cancelled,
    };
    let resp = api.stream(&request, &mut callbacks).expect("stream");

    assert_eq!(seen, vec!["abcd", "efgh", "ij"]);
    assert_eq!(resp.text(), "abcdefghij");
    assert!(ticks > 0, "stream should report idle ticks for UI pumping");
}

// --- sse --------------------------------------------------------------------

#[test]
fn sse_parser_handles_events_split_across_arbitrary_chunks() {
    let mut parser = SseParser::new();
    let wire =
        b"event: content_block_delta\ndata: {\"n\":1}\n\ndata: {\"n\":2}\n\ndata: [DONE]\n\n";

    let mut events = Vec::new();
    for chunk in wire.chunks(3) {
        events.extend(parser.feed(chunk));
    }
    assert_eq!(events, vec!["{\"n\":1}", "{\"n\":2}", "[DONE]"]);
}

#[test]
fn sse_parser_joins_multiline_data_and_ignores_comments() {
    let mut parser = SseParser::new();
    let events = parser.feed(b": keep-alive\nevent: x\ndata: line-one\ndata: line-two\n\n");
    assert_eq!(events, vec!["line-one\nline-two"]);
}

#[test]
fn sse_parser_keeps_partial_lines_until_newline_arrives() {
    let mut parser = SseParser::new();
    assert!(parser.feed(b"data: par").is_empty());
    assert!(parser.feed(b"tial").is_empty());
    let events = parser.feed(b"\n\n");
    assert_eq!(events, vec!["partial"]);
}

// --- http helpers -----------------------------------------------------------

/// Assemble a full HTTP/1.1 response from short fragments.
fn http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut raw = Vec::new();
    raw.extend_from_slice(format!("HTTP/1.1 {status}\r\n").as_bytes());
    raw.extend_from_slice(format!("content-type: {content_type}\r\n").as_bytes());
    raw.extend_from_slice(format!("content-length: {}\r\n", body.len()).as_bytes());
    raw.extend_from_slice(b"connection: close\r\n\r\n");
    raw.extend_from_slice(body);
    raw
}

/// One SSE event: `event:` line, `data:` line, blank terminator.
fn sse_event(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn sse_text_delta(text: &str) -> String {
    sse_event(
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "delta": {"type": "text_delta", "text": text}
        }),
    )
}

/// Accept one connection, read the full request (headers + content-length
/// body), return it to the test after writing `response`.
fn serve_once(response: Vec<u8>) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = stream.read(&mut buf).expect("read request");
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if request_complete(&request).unwrap_or(false) {
                break;
            }
        }
        stream.write_all(&response).expect("write response");
        let _ = stream.shutdown(std::net::Shutdown::Both);
        String::from_utf8_lossy(&request).into_owned()
    });
    (format!("http://{addr}"), handle)
}

/// Returns `Some(true)` once headers and the declared body have arrived.
fn request_complete(request: &[u8]) -> Option<bool> {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
    let content_length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    Some(request.len() >= header_end + 4 + content_length)
}

// --- http -------------------------------------------------------------------

#[test]
fn http_complete_posts_auth_headers_and_parses_fixed_response() {
    let body = serde_json::to_vec(&json!({
        "id": "msg_fixed",
        "content": [{"type": "text", "text": "fixed-http-reply"}],
        "stop_reason": "end_turn"
    }))
    .expect("json");
    let response = http_response("200 OK", "application/json", &body);

    let (base, server) = serve_once(response);
    let mut api = HttpApi::new(&base, "test-key-not-a-secret", "claude-test").expect("http api");
    let resp = api.complete(&echo_request()).expect("complete");
    assert_eq!(resp.text(), "fixed-http-reply");

    let request = server.join().expect("server thread");
    assert!(
        request.starts_with("POST /v1/messages HTTP/1.1"),
        "request line: {request}"
    );
    assert!(
        request.contains("x-api-key: test-key-not-a-secret"),
        "auth header: {request}"
    );
    assert!(
        request.contains("anthropic-version:"),
        "version header: {request}"
    );
    assert!(
        request.contains("\"system\":\"you are a test\""),
        "body: {request}"
    );
}

#[test]
fn http_complete_non_200_response_is_error_with_status_and_body() {
    let body = b"{\"error\":{\"message\":\"bad key\"}}";
    let response = http_response("401 Unauthorized", "application/json", body);

    let (base, server) = serve_once(response);
    let mut api = HttpApi::new(&base, "wrong", "claude-test").expect("http api");
    let err = api.complete(&echo_request()).expect_err("401 must fail");
    let text = format!("{err:#}");
    assert!(
        text.contains("401"),
        "error should carry the status: {text}"
    );
    assert!(
        text.contains("bad key"),
        "error should carry the body: {text}"
    );
    let _ = server.join();
}

#[test]
fn http_stream_delivers_sse_text_deltas() {
    let mut sse = String::new();
    sse.push_str(&sse_event(
        "message_start",
        &json!({"type": "message_start"}),
    ));
    sse.push_str(&sse_text_delta("stream-"));
    sse.push_str(&sse_text_delta("ed"));
    sse.push_str(&sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"}
        }),
    ));
    sse.push_str(&sse_event("message_stop", &json!({"type": "message_stop"})));
    let response = http_response("200 OK", "text/event-stream", sse.as_bytes());

    let (base, server) = serve_once(response);
    let mut api = HttpApi::new(&base, "k", "claude-test").expect("http api");
    let mut deltas: Vec<String> = Vec::new();
    let mut ticks = 0usize;
    let cancelled = std::cell::Cell::new(false);
    let mut callbacks = StreamCallbacks {
        on_event: &mut |event| match event {
            AgentEvent::Text(delta) => deltas.push(delta),
            AgentEvent::Tick => ticks += 1,
        },
        cancelled: &cancelled,
    };
    let resp = api.stream(&echo_request(), &mut callbacks).expect("stream");

    assert_eq!(deltas, vec!["stream-", "ed"]);
    assert_eq!(resp.text(), "stream-ed");
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert!(
        ticks > 0,
        "idle reads must pump ticks so the TUI stays responsive"
    );
    let _ = server.join();
}

#[test]
fn http_new_rejects_https_base_url() {
    let err = HttpApi::new("https://api.anthropic.com", "key", "claude-test")
        .expect_err("https must be rejected without TLS support");
    let text = format!("{err:#}");
    assert!(
        text.contains("TLS") || text.contains("https"),
        "guidance: {text}"
    );
    assert!(
        text.contains("--mock"),
        "guidance should mention the offline path: {text}"
    );
}

#[test]
fn http_stream_survives_idle_reads_until_the_server_answers() {
    let mut sse = String::new();
    sse.push_str(&sse_text_delta("late"));
    sse.push_str(&sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"}
        }),
    ));
    sse.push_str(&sse_event("message_stop", &json!({"type": "message_stop"})));
    let response = http_response("200 OK", "text/event-stream", sse.as_bytes());

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 8192];
        let _ = stream.read(&mut buf);
        // Stall past the client read timeout so the idle path is exercised.
        std::thread::sleep(Duration::from_millis(400));
        stream.write_all(&response).expect("write");
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });

    let mut api = HttpApi::new(format!("http://{addr}"), "k", "claude-test").expect("http api");
    let mut deltas = Vec::new();
    let mut ticks = 0usize;
    let cancelled = std::cell::Cell::new(false);
    let mut callbacks = StreamCallbacks {
        on_event: &mut |event| match event {
            AgentEvent::Text(delta) => deltas.push(delta),
            AgentEvent::Tick => ticks += 1,
        },
        cancelled: &cancelled,
    };
    let resp = api.stream(&echo_request(), &mut callbacks).expect("stream");
    assert_eq!(resp.text(), "late");
    assert_eq!(deltas, vec!["late"]);
    assert!(ticks > 0, "the stall must produce at least one tick");
    let _ = server.join();
}

#[test]
fn http_stream_accumulates_tool_input_json_deltas() {
    let mut sse = String::new();
    sse.push_str(&sse_event(
        "message_start",
        &json!({"type": "message_start"}),
    ));
    sse.push_str(&sse_event(
        "content_block_start",
        &json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": "toolu_1",
                "name": "write_file",
                "input": {}
            }
        }),
    ));
    sse.push_str(&sse_event(
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.txt\",\"con"}
        }),
    ));
    sse.push_str(&sse_event(
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "tent\":\"payload\"}"}
        }),
    ));
    sse.push_str(&sse_event(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": 0}),
    ));
    sse.push_str(&sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": "tool_use"}
        }),
    ));
    sse.push_str(&sse_event("message_stop", &json!({"type": "message_stop"})));
    let response = http_response("200 OK", "text/event-stream", sse.as_bytes());

    let (base, server) = serve_once(response);
    let mut api = HttpApi::new(&base, "k", "claude-test").expect("http api");
    let cancelled = std::cell::Cell::new(false);
    let mut callbacks = StreamCallbacks {
        on_event: &mut |_| {},
        cancelled: &cancelled,
    };
    let resp = api.stream(&echo_request(), &mut callbacks).expect("stream");

    let tools = resp.tool_uses();
    assert_eq!(tools.len(), 1, "one tool_use block should be reported");
    assert_eq!(tools[0].id, "toolu_1");
    assert_eq!(tools[0].name, "write_file");
    assert_eq!(
        tools[0].input,
        json!({"path": "a.txt", "content": "payload"}),
        "input_json_delta fragments must merge into the tool input"
    );
    let _ = server.join();
}

#[test]
fn http_stream_rejects_truncated_stream_without_message_stop() {
    let mut sse = String::new();
    sse.push_str(&sse_text_delta("partial answer"));
    // The server closes the connection before the terminal event, so the
    // accumulated text must not be returned as a successful answer.
    let response = http_response("200 OK", "text/event-stream", sse.as_bytes());

    let (base, server) = serve_once(response);
    let mut api = HttpApi::new(&base, "k", "claude-test").expect("http api");
    let cancelled = std::cell::Cell::new(false);
    let mut callbacks = StreamCallbacks {
        on_event: &mut |_| {},
        cancelled: &cancelled,
    };
    let err = api
        .stream(&echo_request(), &mut callbacks)
        .expect_err("a stream without message_stop must not count as success");
    let text = format!("{err:#}");
    assert!(
        text.contains("message_stop"),
        "error should name the missing terminal event: {text}"
    );
    let _ = server.join();
}

#[test]
fn http_new_rejects_non_loopback_plaintext() {
    let err = HttpApi::new("http://203.0.113.10:8080", "k", "claude-test")
        .expect_err("non-loopback plaintext endpoint must be rejected");
    let text = format!("{err:#}");
    assert!(
        text.contains("loopback"),
        "guidance should name the loopback restriction: {text}"
    );
    assert!(
        text.contains("mock"),
        "guidance should mention the offline path: {text}"
    );
}

#[test]
fn http_new_accepts_loopback_endpoints() {
    for base in [
        "http://127.0.0.1:8080",
        "http://localhost:8080",
        "http://[::1]:8080",
    ] {
        HttpApi::new(base, "k", "claude-test")
            .unwrap_or_else(|err| panic!("loopback endpoint {base} must be accepted: {err:#}"));
    }
}
