//! OpenAI Responses protocol plugin (Codex 0.115's only wire mode).
//!
//! Mirrors the capture in `docs/2026-12-26-codex-spike.md`: `POST /v1/responses`
//! with bearer auth, `stream: true` (SSE is mandatory for codex — a non-stream
//! body is rejected like the anthropic plugin does), an `input[]` transcript
//! carrying `function_call_output` items, function tools plus nameless
//! server-side tools (e.g. `web_search`), and completion only on the
//! `response.completed` event.

use crate::{
    mock::{http::HttpRequest, json::Json},
    protocol::{MockReply, ModelProtocol, ModelRequest, ToolCall, ToolResult},
};

/// Model name advertised in synthetic responses.
const MODEL: &str = "mock-model";

/// OpenAI Responses protocol plugin.
pub struct OpenAiResponsesProtocol;

impl ModelProtocol for OpenAiResponsesProtocol {
    fn id(&self) -> &'static str {
        "openai_responses"
    }

    fn validate(&self, req: &HttpRequest) -> Result<(), String> {
        if req.method != "POST" {
            return Err(format!(
                "openai_responses protocol requires POST, got {}",
                req.method
            ));
        }
        if req.path.split('?').next() != Some("/v1/responses") {
            return Err(format!(
                "openai_responses protocol requires path /v1/responses, got {}",
                req.path
            ));
        }
        if !req.headers.get("authorization").is_some_and(|header| {
            header
                .strip_prefix("Bearer ")
                .is_some_and(|token| !token.trim().is_empty())
        }) {
            return Err(
                "openai_responses protocol requires a non-empty bearer authorization header".into(),
            );
        }
        let body = request_json(req)?;
        match body.get("stream").and_then(Json::as_bool) {
            Some(true) => Ok(()),
            Some(false) => Err("openai_responses protocol requires \"stream\": true".into()),
            None => Err("openai_responses request body requires a boolean \"stream\" field".into()),
        }
    }

    fn parse(&self, req: &HttpRequest) -> Result<ModelRequest, String> {
        let body = request_json(req)?;
        let input = body
            .get("input")
            .and_then(Json::as_array)
            .ok_or_else(|| "openai_responses request body requires an input array".to_string())?;

        let mut prompt = String::new();
        let mut tool_results: Vec<ToolResult> = Vec::new();
        for item in input {
            match item.get("type").and_then(Json::as_str) {
                // The latest user message is the prompt; developer messages are
                // instructions and do not count (verified against the capture).
                Some("message") if item.get("role").and_then(Json::as_str) == Some("user") => {
                    prompt = text_of(item.get("content"));
                }
                Some("function_call_output") => tool_results.push(ToolResult {
                    id: item
                        .get("call_id")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    content: text_of(item.get("output")),
                    // The Responses API carries failures inside `output`; no
                    // explicit error flag exists on the item.
                    is_error: false,
                }),
                _ => {}
            }
        }

        let tools = body
            .get("tools")
            .and_then(Json::as_array)
            .map(|tools| {
                tools
                    .iter()
                    // Server-side tools (web_search) carry no name.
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
        let output_items = match reply {
            MockReply::Text(text) => vec![message_item(text)],
            MockReply::Tools(calls) => calls
                .iter()
                .enumerate()
                .map(|(index, call)| function_call_item(index, call))
                .collect(),
            MockReply::HttpError { message, .. } => {
                let body = format!(
                    "{{\"error\":{{\"message\":{},\"type\":\"invalid_request_error\"}}}}",
                    quote(message)
                );
                return body.into_bytes();
            }
        };
        let response = format!(
            "{{\"id\":\"resp_mock\",\"object\":\"response\",\"status\":\"completed\",\"model\":{},\"output\":[{}],\"usage\":{{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}}",
            quote(MODEL),
            output_items.join(","),
        );
        if !stream {
            return response.into_bytes();
        }
        // codex routes every SSE frame by its `data.type` tag and takes output
        // items only from `output_item.done` events (the completed event just
        // reports status/usage). Without both it waits forever for the stream
        // to "complete" and re-POSTs the request.
        let mut out = format!(
            "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_mock\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":{},\"output\":[]}}}}\n\n",
            quote(MODEL),
        );
        for (index, item) in output_items.iter().enumerate() {
            out.push_str(&format!(
                "event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":{index},\"item\":{item}}}\n\n"
            ));
            out.push_str(&format!(
                "event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":{index},\"item\":{item}}}\n\n"
            ));
        }
        out.push_str(&format!(
            "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{response}}}\n\n"
        ));
        out.into_bytes()
    }
}

/// One `function_call` output item. The Responses API carries `arguments` as
/// a string containing JSON, not as a parsed object (codex's model comment).
fn function_call_item(index: usize, call: &ToolCall) -> String {
    format!(
        "{{\"type\":\"function_call\",\"id\":\"fc_{index}\",\"call_id\":{},\"name\":{},\"arguments\":{},\"status\":\"completed\"}}",
        quote(&call.id),
        quote(&call.name),
        quote(&call.input_json),
    )
}

/// One assistant message output item carrying final text.
fn message_item(text: &str) -> String {
    format!(
        "{{\"type\":\"message\",\"id\":\"msg_mock\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":{}}}],\"status\":\"completed\"}}",
        quote(text)
    )
}

/// Parse the request body as JSON, reporting protocol-shaped errors.
fn request_json(req: &HttpRequest) -> Result<Json, String> {
    let text = std::str::from_utf8(&req.body)
        .map_err(|_| "openai_responses request body is not valid utf-8".to_string())?;
    Json::parse(text).map_err(|err| format!("invalid openai_responses request json: {err}"))
}

/// Text of a string value or of the text blocks in a content/output array.
fn text_of(value: Option<&Json>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    let Some(items) = value.as_array() else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|item| item.get("text").and_then(Json::as_str))
        .collect::<Vec<_>>()
        .join("")
}

/// JSON string literal including surrounding quotes.
fn quote(value: &str) -> String {
    format!("\"{}\"", crate::mock::json::quote(value))
}
