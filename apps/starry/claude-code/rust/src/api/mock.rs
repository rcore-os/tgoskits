//! Offline mock transport: fixed, scripted replies with no network access.

use std::collections::VecDeque;

use anyhow::bail;
use serde_json::Value;

use super::{
    ChatRequest, ClaudeApi, StreamCallbacks,
    protocol::{ApiResponse, ContentBlock},
};

/// Fixed reply returned by [`MockApi::fixed_text`], also used as the CLI's
/// offline default so runs are visibly deterministic.
pub const DEFAULT_MOCK_TEXT: &str = "MOCK_CLAUDE_RESPONSE";

/// One canned reply returned by [`MockApi`].
#[derive(Debug, Clone)]
pub enum MockReply {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// Transport-level failure surfaced as an `Err`.
    Failure(String),
}

/// Deterministic API double.
///
/// [`MockApi::scripted`] consumes replies in order and fails once exhausted;
/// [`MockApi::fixed_text`] returns the same text forever. Neither variant ever
/// opens a socket, which keeps tests and offline runs reproducible.
#[derive(Debug, Clone)]
pub struct MockApi {
    script: VecDeque<MockReply>,
    fixed: Option<MockReply>,
}

impl MockApi {
    /// Consume `replies` in order; an exhausted script is an error.
    pub fn scripted(replies: impl IntoIterator<Item = MockReply>) -> Self {
        Self {
            script: replies.into_iter().collect(),
            fixed: None,
        }
    }

    /// Always return the same text, never exhausting.
    pub fn fixed_text(text: impl Into<String>) -> Self {
        Self {
            script: VecDeque::new(),
            fixed: Some(MockReply::Text(text.into())),
        }
    }

    fn take_reply(&mut self) -> anyhow::Result<MockReply> {
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        match self.script.pop_front() {
            Some(reply) => Ok(reply),
            None => bail!("mock script exhausted"),
        }
    }

    fn into_response(reply: MockReply) -> anyhow::Result<ApiResponse> {
        match reply {
            MockReply::Text(text) => Ok(ApiResponse {
                stop_reason: Some("end_turn".into()),
                content: vec![ContentBlock::Text { text }],
            }),
            MockReply::ToolUse { id, name, input } => Ok(ApiResponse {
                stop_reason: Some("tool_use".into()),
                content: vec![ContentBlock::ToolUse { id, name, input }],
            }),
            MockReply::Failure(message) => bail!("{}", message),
        }
    }
}

impl ClaudeApi for MockApi {
    fn complete(&mut self, _request: &ChatRequest) -> anyhow::Result<ApiResponse> {
        Self::into_response(self.take_reply()?)
    }

    fn stream(
        &mut self,
        _request: &ChatRequest,
        callbacks: &mut StreamCallbacks<'_>,
    ) -> anyhow::Result<ApiResponse> {
        let response = Self::into_response(self.take_reply()?)?;
        let text = response.text();
        for chunk in chunk_chars(&text, 4) {
            if callbacks.is_cancelled() {
                anyhow::bail!("stream cancelled by user");
            }
            callbacks.text(&chunk);
            callbacks.tick();
        }
        if text.is_empty() {
            callbacks.tick();
        }
        if callbacks.is_cancelled() {
            anyhow::bail!("stream cancelled by user");
        }
        Ok(response)
    }
}

/// Split `text` into fixed-size character chunks (never splitting UTF-8).
fn chunk_chars(text: &str, size: usize) -> Vec<String> {
    text.chars()
        .collect::<Vec<_>>()
        .chunks(size)
        .map(|chunk| chunk.iter().collect())
        .collect()
}
