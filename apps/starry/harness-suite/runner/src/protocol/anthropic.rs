//! Anthropic Messages protocol plugin.
//!
//! Validates `POST /v1/messages` requests and translates them into the neutral
//! [`ModelRequest`] form. Replies are encoded as Anthropic Messages JSON or as
//! server-sent events, following the framing used by the reference mock in
//! `apps/starry/claw-code-regression/mock-anthropic`.

use crate::{
    mock::{http::HttpRequest, json::Json},
    protocol::{MockReply, ModelProtocol, ModelRequest, ToolResult},
};

/// Model name advertised in synthetic responses.
const MODEL: &str = "mock-model";
/// Message id advertised in synthetic responses.
const MESSAGE_ID: &str = "msg_mock";

/// Anthropic Messages protocol plugin.
pub struct AnthProtocol;

impl ModelProtocol for AnthProtocol {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn validate(&self, req: &HttpRequest) -> Result<(), String> {
        if req.method != "POST" {
            return Err(format!(
                "anthropic protocol requires POST, got {}",
                req.method
            ));
        }
        // The request target includes the query string; the endpoint must be
        // exactly `/v1/messages` so a typo like `/v1/messages-typo` or a
        // nested path cannot masquerade as the contract route.
        if req.path.split('?').next() != Some("/v1/messages") {
            return Err(format!(
                "anthropic protocol requires path /v1/messages, got {}",
                req.path
            ));
        }
        if !req
            .headers
            .get("x-api-key")
            .is_some_and(|key| !key.trim().is_empty())
        {
            return Err("anthropic protocol requires a non-empty x-api-key header".into());
        }
        if !req
            .headers
            .get("anthropic-version")
            .is_some_and(|version| !version.trim().is_empty())
        {
            return Err("anthropic protocol requires a non-empty anthropic-version header".into());
        }
        let body = request_json(req)?;
        match body.get("stream").and_then(Json::as_bool) {
            Some(true) => Ok(()),
            Some(false) => Err("anthropic protocol requires \"stream\": true".into()),
            None => Err("anthropic request body requires a boolean \"stream\" field".into()),
        }
    }

    fn parse(&self, req: &HttpRequest) -> Result<ModelRequest, String> {
        let body = request_json(req)?;
        let messages = body
            .get("messages")
            .and_then(Json::as_array)
            .ok_or_else(|| "anthropic request body requires a messages array".to_string())?;
        let last_user = messages
            .iter()
            .rev()
            .find(|message| message.get("role").and_then(Json::as_str) == Some("user"));

        let mut prompt = String::new();
        let mut tool_results: Vec<ToolResult> = Vec::new();
        if let Some(user) = last_user {
            if let Some(content) = user.get("content") {
                prompt = text_of(content);
                if let Some(blocks) = content.as_array() {
                    for block in blocks {
                        if block.get("type").and_then(Json::as_str) != Some("tool_result") {
                            continue;
                        }
                        let id = block
                            .get("tool_use_id")
                            .and_then(Json::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let result = ToolResult {
                            id: id.clone(),
                            content: text_of_option(block.get("content")),
                            is_error: block
                                .get("is_error")
                                .and_then(Json::as_bool)
                                .unwrap_or(false),
                        };
                        // Every listing is kept as sent: a duplicate id in one
                        // request is a contradictory re-listing, and the
                        // caller (check_tool_result) rules on it instead of the
                        // parse silently picking a winner.
                        tool_results.push(result);
                    }
                }
            }
        }

        let tools = body
            .get("tools")
            .and_then(Json::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(Json::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        Ok(ModelRequest {
            prompt,
            tools,
            tool_results,
            stream: true,
            request_index: 0,
        })
    }

    fn encode(&self, reply: &MockReply, stream: bool) -> Vec<u8> {
        if stream {
            encode_sse(reply).into_bytes()
        } else {
            encode_json(reply).into_bytes()
        }
    }
}

/// Parse the request body as JSON, reporting protocol-shaped errors.
fn request_json(req: &HttpRequest) -> Result<Json, String> {
    let text = std::str::from_utf8(&req.body)
        .map_err(|_| "anthropic request body is not valid utf-8".to_string())?;
    Json::parse(text).map_err(|err| format!("invalid anthropic request json: {err}"))
}

/// Text of a string content value or of the text blocks in a content array.
fn text_of(content: &Json) -> String {
    match content {
        Json::Str(text) => text.clone(),
        Json::Arr(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Json::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Json::as_str))
            .collect::<String>(),
        _ => String::new(),
    }
}

fn text_of_option(content: Option<&Json>) -> String {
    content.map(text_of).unwrap_or_default()
}

fn obj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Obj(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn string(value: &str) -> Json {
    Json::Str(value.to_string())
}

fn index_json(index: usize) -> Json {
    Json::Num(index.to_string())
}

fn usage(output_tokens: u64) -> Json {
    obj(vec![
        ("input_tokens", Json::Num("16".into())),
        ("cache_creation_input_tokens", Json::Num("0".into())),
        ("cache_read_input_tokens", Json::Num("0".into())),
        ("output_tokens", Json::Num(output_tokens.to_string())),
    ])
}

fn message_start() -> Json {
    obj(vec![
        ("type", string("message_start")),
        (
            "message",
            obj(vec![
                ("id", string(MESSAGE_ID)),
                ("type", string("message")),
                ("role", string("assistant")),
                ("content", Json::Arr(Vec::new())),
                ("model", string(MODEL)),
                ("stop_reason", Json::Null),
                ("stop_sequence", Json::Null),
                ("usage", usage(0)),
            ]),
        ),
    ])
}

fn message_delta(stop_reason: &str) -> Json {
    obj(vec![
        ("type", string("message_delta")),
        (
            "delta",
            obj(vec![
                ("stop_reason", string(stop_reason)),
                ("stop_sequence", Json::Null),
            ]),
        ),
        ("usage", usage(8)),
    ])
}

fn content_block_start(index: usize, block: Json) -> Json {
    obj(vec![
        ("type", string("content_block_start")),
        ("index", index_json(index)),
        ("content_block", block),
    ])
}

fn content_block_delta(index: usize, delta: Json) -> Json {
    obj(vec![
        ("type", string("content_block_delta")),
        ("index", index_json(index)),
        ("delta", delta),
    ])
}

fn content_block_stop(index: usize) -> Json {
    obj(vec![
        ("type", string("content_block_stop")),
        ("index", index_json(index)),
    ])
}

fn message_stop() -> Json {
    obj(vec![("type", string("message_stop"))])
}

fn push_sse(out: &mut String, event: &str, data: &Json) {
    out.push_str("event: ");
    out.push_str(event);
    out.push_str("\ndata: ");
    out.push_str(&data.to_compact_string());
    out.push_str("\n\n");
}

fn encode_sse(reply: &MockReply) -> String {
    let mut out = String::new();
    push_sse(&mut out, "message_start", &message_start());
    match reply {
        MockReply::Text(text) => {
            push_sse(
                &mut out,
                "content_block_start",
                &content_block_start(0, obj(vec![("type", string("text")), ("text", string(""))])),
            );
            push_sse(
                &mut out,
                "content_block_delta",
                &content_block_delta(
                    0,
                    obj(vec![("type", string("text_delta")), ("text", string(text))]),
                ),
            );
            push_sse(&mut out, "content_block_stop", &content_block_stop(0));
            push_sse(&mut out, "message_delta", &message_delta("end_turn"));
            push_sse(&mut out, "message_stop", &message_stop());
        }
        MockReply::Tools(calls) => {
            for (index, call) in calls.iter().enumerate() {
                push_sse(
                    &mut out,
                    "content_block_start",
                    &content_block_start(
                        index,
                        obj(vec![
                            ("type", string("tool_use")),
                            ("id", string(&call.id)),
                            ("name", string(&call.name)),
                            ("input", obj(Vec::new())),
                        ]),
                    ),
                );
                push_sse(
                    &mut out,
                    "content_block_delta",
                    &content_block_delta(
                        index,
                        obj(vec![
                            ("type", string("input_json_delta")),
                            ("partial_json", string(&call.input_json)),
                        ]),
                    ),
                );
                push_sse(&mut out, "content_block_stop", &content_block_stop(index));
            }
            push_sse(&mut out, "message_delta", &message_delta("tool_use"));
            push_sse(&mut out, "message_stop", &message_stop());
        }
        MockReply::HttpError { status, message } => {
            push_sse(&mut out, "error", &error_json(*status, message));
        }
    }
    out
}

fn encode_json(reply: &MockReply) -> String {
    match reply {
        MockReply::Text(text) => message_json(
            vec![obj(vec![("type", string("text")), ("text", string(text))])],
            "end_turn",
        )
        .to_compact_string(),
        MockReply::Tools(calls) => {
            let content = calls
                .iter()
                .map(|call| {
                    obj(vec![
                        ("type", string("tool_use")),
                        ("id", string(&call.id)),
                        ("name", string(&call.name)),
                        ("input", tool_input(&call.input_json)),
                    ])
                })
                .collect();
            message_json(content, "tool_use").to_compact_string()
        }
        MockReply::HttpError { status, message } => {
            error_json(*status, message).to_compact_string()
        }
    }
}

fn message_json(content: Vec<Json>, stop_reason: &str) -> Json {
    obj(vec![
        ("id", string(MESSAGE_ID)),
        ("type", string("message")),
        ("role", string("assistant")),
        ("content", Json::Arr(content)),
        ("model", string(MODEL)),
        ("stop_reason", string(stop_reason)),
        ("stop_sequence", Json::Null),
        ("usage", usage(8)),
    ])
}

/// Tool `input` must be a JSON object; fall back to `{}` for malformed scripts.
fn tool_input(input_json: &str) -> Json {
    match Json::parse(input_json) {
        Ok(input @ Json::Obj(_)) => input,
        _ => obj(Vec::new()),
    }
}

fn error_json(status: u16, message: &str) -> Json {
    obj(vec![
        ("type", string("error")),
        (
            "error",
            obj(vec![
                ("type", string(error_type(status))),
                ("message", string(message)),
            ]),
        ),
    ])
}

fn error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mock::{http::HttpRequest, json::Json},
        protocol::{MockReply, ModelProtocol, ToolCall, ToolResult, protocol_by_id},
    };

    const REQUEST_BODY: &str = r#"{"stream":true,"messages":[],"tools":[]}"#;

    fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpRequest {
        HttpRequest {
            method: method.to_string(),
            path: path.to_string(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), (*value).to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn headers() -> Vec<(&'static str, &'static str)> {
        vec![
            ("x-api-key", "test-key"),
            ("anthropic-version", "2023-06-01"),
            ("content-type", "application/json"),
        ]
    }

    fn valid_request() -> HttpRequest {
        request("POST", "/v1/messages", &headers(), REQUEST_BODY)
    }

    #[test]
    fn validates_method_path_headers_and_stream() {
        let protocol = AnthProtocol;
        assert!(protocol.validate(&valid_request()).is_ok());

        let with_query = request("POST", "/v1/messages?beta=true", &headers(), REQUEST_BODY);
        assert!(protocol.validate(&with_query).is_ok());

        // Same-prefix paths must be rejected: only `/v1/messages` (optionally
        // with a query string) is the Anthropic endpoint.
        let typo = request("POST", "/v1/messages-typo", &headers(), REQUEST_BODY);
        assert!(
            protocol.validate(&typo).is_err(),
            "/v1/messages-typo must not validate as the messages endpoint"
        );
        let nested = request("POST", "/v1/messages/extra", &headers(), REQUEST_BODY);
        assert!(
            protocol.validate(&nested).is_err(),
            "/v1/messages/extra must not validate as the messages endpoint"
        );

        let get = request("GET", "/v1/messages", &headers(), REQUEST_BODY);
        assert!(protocol.validate(&get).is_err());

        let wrong_path = request("POST", "/v1/chat/completions", &headers(), REQUEST_BODY);
        assert!(protocol.validate(&wrong_path).is_err());

        let missing_key = request(
            "POST",
            "/v1/messages",
            &[("anthropic-version", "2023-06-01")],
            REQUEST_BODY,
        );
        match protocol.validate(&missing_key) {
            Err(message) => assert!(message.contains("x-api-key"), "{message}"),
            Ok(()) => panic!("missing x-api-key must be rejected"),
        }

        let mut no_version = headers();
        no_version.retain(|(name, _)| *name != "anthropic-version");
        assert!(
            protocol
                .validate(&request("POST", "/v1/messages", &no_version, REQUEST_BODY))
                .is_err()
        );

        let non_streaming = request(
            "POST",
            "/v1/messages",
            &headers(),
            r#"{"stream":false,"messages":[]}"#,
        );
        match protocol.validate(&non_streaming) {
            Err(message) => assert!(message.contains("stream"), "{message}"),
            Ok(()) => panic!("stream:false must be rejected"),
        }

        let invalid_json = request("POST", "/v1/messages", &headers(), "not json");
        assert!(protocol.validate(&invalid_json).is_err());
    }

    #[test]
    fn parses_prompt_tools_and_tool_results() {
        let body = r#"{
            "stream": true,
            "tools": [
                {"name": "write_file", "input_schema": {}},
                {"name": "read_file"}
            ],
            "messages": [
                {"role": "user", "content": "older prompt"},
                {"role": "assistant", "content": [{"type": "text", "text": "ok"}]},
                {"role": "user", "content": [
                    {"type": "text", "text": "please "},
                    {"type": "text", "text": "write it"},
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "first", "is_error": false},
                    {"type": "tool_result", "tool_use_id": "call_2", "content": [{"type": "text", "text": "boom"}], "is_error": true},
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "second", "is_error": true}
                ]}
            ]
        }"#;
        let parsed = AnthProtocol
            .parse(&request("POST", "/v1/messages", &headers(), body))
            .expect("request parses");

        assert_eq!(parsed.prompt, "please write it");
        assert_eq!(
            parsed.tools,
            vec!["write_file".to_string(), "read_file".to_string()]
        );
        assert!(parsed.stream);
        assert_eq!(parsed.request_index, 0);
        // Listings are kept exactly as sent — including a duplicate id. The
        // parse must not silently pick a winner for a contradictory
        // re-listing; that ruling belongs to check_tool_result (see the
        // duplicate-id regression in dimensions::tests).
        assert_eq!(parsed.tool_results.len(), 3);
        assert_eq!(
            parsed.tool_results[0],
            ToolResult {
                id: "call_1".into(),
                content: "first".into(),
                is_error: false,
            }
        );
        assert_eq!(
            parsed.tool_results[1],
            ToolResult {
                id: "call_2".into(),
                content: "boom".into(),
                is_error: true,
            }
        );
        assert_eq!(
            parsed.tool_results[2],
            ToolResult {
                id: "call_1".into(),
                content: "second".into(),
                is_error: true,
            }
        );
    }

    /// Split an SSE body into `(event name, parsed data)` pairs.
    fn sse_events(bytes: &[u8]) -> Vec<(String, Json)> {
        let text = std::str::from_utf8(bytes).expect("sse is utf-8");
        text.split("\n\n")
            .filter(|event| !event.is_empty())
            .map(|event| {
                let mut name = None;
                let mut data = None;
                for line in event.lines() {
                    if let Some(value) = line.strip_prefix("event: ") {
                        name = Some(value.to_string());
                    } else if let Some(value) = line.strip_prefix("data: ") {
                        data = Some(Json::parse(value).expect("event data is json"));
                    }
                }
                (name.expect("event name"), data.expect("event data"))
            })
            .collect()
    }

    #[test]
    fn encodes_tool_use_sse() {
        let input_json = r#"{"path":"a.txt","content":"hi"}"#;
        let bytes = AnthProtocol.encode(
            &MockReply::Tools(vec![ToolCall {
                id: "toolu_1".into(),
                name: "write_file".into(),
                input_json: input_json.into(),
            }]),
            true,
        );
        let events = sse_events(&bytes);
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );

        assert_eq!(
            events[0].1.get("type").and_then(Json::as_str),
            Some("message_start")
        );
        assert_eq!(
            events[0]
                .1
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Json::as_str),
            Some("assistant")
        );

        let block = events[1].1.get("content_block").expect("content block");
        assert_eq!(block.get("type").and_then(Json::as_str), Some("tool_use"));
        assert_eq!(block.get("id").and_then(Json::as_str), Some("toolu_1"));
        assert_eq!(block.get("name").and_then(Json::as_str), Some("write_file"));
        assert_eq!(block.get("input"), Some(&Json::Obj(vec![])));

        let delta = events[2].1.get("delta").expect("delta");
        assert_eq!(
            delta.get("type").and_then(Json::as_str),
            Some("input_json_delta")
        );
        assert_eq!(
            delta.get("partial_json").and_then(Json::as_str),
            Some(input_json)
        );

        let stop_reason = events[4]
            .1
            .get("delta")
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(Json::as_str);
        assert_eq!(stop_reason, Some("tool_use"));

        let raw = std::str::from_utf8(&bytes).expect("utf-8 sse");
        assert!(raw.contains("event: message_stop\n"), "{raw}");
    }

    #[test]
    fn encodes_text_sse_with_text_delta() {
        let text = "hello \"world\"\n你好";
        let bytes = AnthProtocol.encode(&MockReply::Text(text.into()), true);
        let events = sse_events(&bytes);
        let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );

        let delta = events[2].1.get("delta").expect("delta");
        assert_eq!(delta.get("type").and_then(Json::as_str), Some("text_delta"));
        assert_eq!(delta.get("text").and_then(Json::as_str), Some(text));

        let stop_reason = events[4]
            .1
            .get("delta")
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(Json::as_str);
        assert_eq!(stop_reason, Some("end_turn"));

        let raw = std::str::from_utf8(&bytes).expect("utf-8 sse");
        assert!(
            raw.contains("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"),
            "{raw}"
        );
    }

    #[test]
    fn encodes_non_streaming_json_message() {
        let bytes = AnthProtocol.encode(&MockReply::Text("plain".into()), false);
        let message = Json::parse(std::str::from_utf8(&bytes).expect("utf-8 body")).expect("json");
        assert_eq!(message.get("type").and_then(Json::as_str), Some("message"));
        assert_eq!(
            message.get("role").and_then(Json::as_str),
            Some("assistant")
        );
        assert_eq!(
            message.get("stop_reason").and_then(Json::as_str),
            Some("end_turn")
        );
        let content = message
            .get("content")
            .and_then(Json::as_array)
            .expect("content blocks");
        assert_eq!(content[0].get("type").and_then(Json::as_str), Some("text"));
        assert_eq!(content[0].get("text").and_then(Json::as_str), Some("plain"));

        let bytes = AnthProtocol.encode(
            &MockReply::Tools(vec![ToolCall {
                id: "t1".into(),
                name: "write_file".into(),
                input_json: r#"{"path":"x"}"#.into(),
            }]),
            false,
        );
        let message = Json::parse(std::str::from_utf8(&bytes).expect("utf-8 body")).expect("json");
        assert_eq!(
            message.get("stop_reason").and_then(Json::as_str),
            Some("tool_use")
        );
        let content = message
            .get("content")
            .and_then(Json::as_array)
            .expect("content blocks");
        assert_eq!(
            content[0].get("type").and_then(Json::as_str),
            Some("tool_use")
        );
        assert_eq!(
            content[0]
                .get("input")
                .and_then(|input| input.get("path"))
                .and_then(Json::as_str),
            Some("x")
        );
    }

    #[test]
    fn protocol_by_id_registers_anthropic() {
        let protocol = protocol_by_id("anthropic").expect("anthropic is registered");
        assert_eq!(protocol.id(), "anthropic");
        assert!(protocol_by_id("openai-chat").is_none());
        assert!(protocol_by_id("").is_none());
    }
}
