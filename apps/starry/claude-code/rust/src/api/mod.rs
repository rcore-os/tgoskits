//! Claude API abstraction: transport-agnostic request/response surface.
//!
//! Two transports implement [`ClaudeApi`]: the offline [`mock::MockApi`] used
//! by default and by the test suite, and [`http::HttpApi`] for plaintext HTTP
//! endpoints (local proxies or mock servers; TLS is intentionally not bundled).

pub mod http;
pub mod mock;
pub mod protocol;
pub mod sse;

use std::cell::Cell;

use anyhow::Result;
use protocol::{ApiResponse, Message, ToolSpec};

/// One completion request handed to a [`ClaudeApi`] transport.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
}

/// Events emitted while a task or stream is in flight.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// A chunk of streamed assistant text.
    Text(String),
    /// A pump opportunity: transport idle or tool-wait tick.
    Tick,
}

/// Callbacks driving UI updates while a streaming response is in flight.
///
/// A single `on_event` closure keeps one owner for all UI state, which avoids
/// overlapping mutable borrows when both text and ticks need the same app.
/// `cancelled` is shared pull-state: transports check it on every tick and
/// abort with a "cancelled by user" error once it is set.
pub struct StreamCallbacks<'a> {
    pub on_event: &'a mut dyn FnMut(AgentEvent),
    pub cancelled: &'a Cell<bool>,
}

impl StreamCallbacks<'_> {
    fn text(&mut self, chunk: &str) {
        (self.on_event)(AgentEvent::Text(chunk.to_string()));
    }

    fn tick(&mut self) {
        (self.on_event)(AgentEvent::Tick);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.get()
    }
}

/// A Claude Messages API transport.
pub trait ClaudeApi {
    /// Perform one non-streaming completion turn.
    fn complete(&mut self, request: &ChatRequest) -> Result<ApiResponse>;

    /// Perform one streaming turn, emitting [`AgentEvent::Text`] per chunk.
    fn stream(
        &mut self,
        request: &ChatRequest,
        callbacks: &mut StreamCallbacks<'_>,
    ) -> Result<ApiResponse>;
}
