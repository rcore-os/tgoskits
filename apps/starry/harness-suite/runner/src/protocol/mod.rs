//! Protocol-neutral model wire types shared by the mock server and plugins.
//!
//! A plugin translates an [`HttpRequest`] into a [`ModelRequest`] and encodes
//! a [`MockReply`] back into the wire format (JSON or SSE). The engine only
//! ever sees these neutral types, never protocol-specific JSON.

pub mod anthropic;
pub mod openai_responses;

use crate::mock::http::HttpRequest;

/// Protocol-neutral view of one model request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRequest {
    /// The latest user prompt/message, flattened to text.
    pub prompt: String,
    /// Names of the tools advertised by the harness in this request.
    pub tools: Vec<String>,
    /// Tool results the harness is reporting back.
    pub tool_results: Vec<ToolResult>,
    /// Whether the harness asked for a streaming (SSE) response.
    pub stream: bool,
    /// Request sequence number assigned by the mock server (0-based per server).
    pub request_index: u64,
}

/// One tool result reported by the harness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolResult {
    /// Protocol-level id of the tool call this result answers.
    pub id: String,
    /// Result content as text.
    pub content: String,
    /// Whether the harness itself flagged the tool execution as failed.
    pub is_error: bool,
}

/// One tool call the mock asks the harness to execute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCall {
    /// Protocol-level id the harness must echo back in its tool result.
    pub id: String,
    /// Tool name, already mapped to the harness's own tool name.
    pub name: String,
    /// Raw JSON object describing the tool input.
    pub input_json: String,
}

/// Scripted reply the mock server hands to a protocol plugin for encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockReply {
    /// Final assistant text.
    Text(String),
    /// One or more tool calls for the harness to execute.
    Tools(Vec<ToolCall>),
    /// Fail the HTTP request with a protocol-shaped error body.
    HttpError { status: u16, message: String },
}

/// Wire-format plugin spoken to the harness under test.
///
/// Plugins parse requests and encode replies; they know nothing about agents
/// or dimensions. `Send` only (not `Sync`): the server serialises access.
pub trait ModelProtocol: Send {
    /// Stable protocol id, e.g. `anthropic`.
    fn id(&self) -> &'static str;

    /// Validate routing/auth/streaming requirements before parsing.
    fn validate(&self, req: &HttpRequest) -> Result<(), String>;

    /// Translate a validated request into protocol-neutral form.
    fn parse(&self, req: &HttpRequest) -> Result<ModelRequest, String>;

    /// Encode `reply` as JSON (`stream == false`) or SSE (`stream == true`).
    fn encode(&self, reply: &MockReply, stream: bool) -> Vec<u8>;
}

/// Look up a protocol plugin by its stable id.
///
/// Returns `None` for ids that are registered in the adapter manifest but not
/// implemented in this runner.
pub fn protocol_by_id(id: &str) -> Option<Box<dyn ModelProtocol>> {
    match id {
        "anthropic" => Some(Box::new(anthropic::AnthProtocol)),
        "openai_responses" => Some(Box::new(openai_responses::OpenAiResponsesProtocol)),
        _ => None,
    }
}
