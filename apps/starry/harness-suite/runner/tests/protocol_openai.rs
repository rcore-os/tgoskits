//! OpenAI Responses protocol plugin: validation, neutral parsing, and reply
//! encoding (JSON + SSE). Request shapes mirror the Codex 0.115 capture in
//! `docs/2026-12-26-codex-spike.md` (`POST /v1/responses`, bearer auth,
//! `stream: true`, `input[]` transcript, nameless server-side tools).

use std::collections::BTreeMap;

use harness_suite::mock::http::HttpRequest;
use harness_suite::protocol::{
    MockReply, ModelProtocol, ToolCall, openai_responses::OpenAiResponsesProtocol,
};

fn request(body: &str) -> HttpRequest {
    let mut headers = BTreeMap::new();
    headers.insert("authorization".into(), "Bearer sk-mock".into());
    HttpRequest {
        method: "POST".into(),
        path: "/v1/responses".into(),
        headers,
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn validate_accepts_bearer_post_responses_with_stream() {
    let proto = OpenAiResponsesProtocol;
    assert_eq!(proto.id(), "openai_responses");
    assert!(proto.validate(&request(r#"{"stream":true}"#)).is_ok());
    // Query strings after the exact endpoint are allowed.
    let mut q = request(r#"{"stream":true}"#);
    q.path = "/v1/responses?include=reasoning".into();
    assert!(proto.validate(&q).is_ok());
}

#[test]
fn validate_rejects_wrong_route_method_auth_and_stream() {
    let proto = OpenAiResponsesProtocol;

    let mut wrong_path = request(r#"{"stream":true}"#);
    wrong_path.path = "/v1/responses-typo".into();
    assert!(proto.validate(&wrong_path).is_err());

    let mut nested_path = request(r#"{"stream":true}"#);
    nested_path.path = "/v1/responses/extra".into();
    assert!(proto.validate(&nested_path).is_err());

    let mut wrong_method = request(r#"{"stream":true}"#);
    wrong_method.method = "GET".into();
    assert!(proto.validate(&wrong_method).is_err());

    let mut no_auth = request(r#"{"stream":true}"#);
    no_auth.headers.remove("authorization");
    assert!(proto.validate(&no_auth).is_err());

    let mut empty_auth = request(r#"{"stream":true}"#);
    empty_auth
        .headers
        .insert("authorization".into(), "Bearer   ".into());
    assert!(proto.validate(&empty_auth).is_err());

    assert!(proto.validate(&request(r#"{"stream":false}"#)).is_err());
    assert!(proto.validate(&request(r#"{"model":"m"}"#)).is_err());
}

#[test]
fn parse_reads_prompt_tools_and_function_call_outputs() {
    let proto = OpenAiResponsesProtocol;
    // Mirrors the capture: developer + user messages, a running transcript with
    // function_call_output items, function tools plus a nameless web_search.
    let body = r#"{
        "instructions": "system stuff",
        "model": "mock-model",
        "stream": true,
        "input": [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev instr"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "first ask"}]},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok bytes"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "latest ask"}]}
        ],
        "tools": [
            {"type": "function", "name": "exec_command", "parameters": {}},
            {"type": "web_search"}
        ]
    }"#;
    let parsed = proto.parse(&request(body)).unwrap();
    assert_eq!(parsed.prompt, "latest ask");
    assert_eq!(parsed.tools, vec!["exec_command".to_string()]);
    assert_eq!(parsed.tool_results.len(), 1);
    assert_eq!(parsed.tool_results[0].id, "call_1");
    assert_eq!(parsed.tool_results[0].content, "ok bytes");
    assert!(!parsed.tool_results[0].is_error);
    assert!(parsed.stream);
}

#[test]
fn parse_accepts_plain_string_content() {
    let proto = OpenAiResponsesProtocol;
    let body = r#"{"stream":true,"input":[{"type":"message","role":"user","content":"plain"}]}"#;
    let parsed = proto.parse(&request(body)).unwrap();
    assert_eq!(parsed.prompt, "plain");
    assert!(parsed.tool_results.is_empty());
}

#[test]
fn encode_json_text_and_tool_calls() {
    let proto = OpenAiResponsesProtocol;

    let text = String::from_utf8(proto.encode(&MockReply::Text("hello".into()), false)).unwrap();
    assert!(text.contains("\"object\":\"response\""), "{text}");
    assert!(text.contains("\"status\":\"completed\""), "{text}");
    assert!(text.contains("\"type\":\"message\""), "{text}");
    assert!(text.contains("hello"), "{text}");

    let tools = String::from_utf8(proto.encode(
        &MockReply::Tools(vec![ToolCall {
            id: "tc_1".into(),
            name: "write_file".into(),
            input_json: r#"{"path":"a.txt"}"#.into(),
        }]),
        false,
    ))
    .unwrap();
    assert!(tools.contains("\"type\":\"function_call\""), "{tools}");
    assert!(tools.contains("\"call_id\":\"tc_1\""), "{tools}");
    assert!(tools.contains("\"name\":\"write_file\""), "{tools}");
    assert!(tools.contains("\"arguments\"") && tools.contains("a.txt"), "{tools}");
}

#[test]
fn encode_sse_frames_created_items_then_completed() {
    let proto = OpenAiResponsesProtocol;

    let text = String::from_utf8(proto.encode(&MockReply::Text("hi".into()), true)).unwrap();
    // codex routes every SSE frame by its `data.type` tag, not the event line.
    assert!(
        text.contains("event: response.created")
            && text.contains("data: {\"type\":\"response.created\",\"response\""),
        "{text}"
    );
    // Output items are delivered through output_item.done events.
    assert!(
        text.contains("event: response.output_item.done")
            && text.contains("{\"type\":\"message\"")
            && text.contains("\"hi\""),
        "{text}"
    );
    // The completed event wraps the response object; codex only accepts a
    // usage block that carries total_tokens.
    assert!(
        text.contains("event: response.completed")
            && text.contains("data: {\"type\":\"response.completed\",\"response\"")
            && text.contains("\"total_tokens\":2"),
        "{text}"
    );
    assert!(text.ends_with("\n\n"), "{text:?}");

    let tools = String::from_utf8(
        proto.encode(
            &MockReply::Tools(vec![ToolCall {
                id: "tc_2".into(),
                name: "exec_command".into(),
                input_json: r#"{"command":["echo","x"]}"#.into(),
            }]),
            true,
        ),
    )
    .unwrap();
    assert!(
        tools.contains("event: response.output_item.done")
            && tools.contains("\"type\":\"function_call\"")
            && tools.contains("\"call_id\":\"tc_2\"")
            && tools.contains("\"name\":\"exec_command\"")
            && tools.contains("\"status\":\"completed\""),
        "{tools}"
    );
    assert!(
        tools.contains("data: {\"type\":\"response.completed\",\"response\""),
        "{tools}"
    );
    assert!(tools.ends_with("\n\n"), "{tools:?}");
}
