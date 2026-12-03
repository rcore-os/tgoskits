//! Non-interactive agent loop: prompt → model → tools → final answer.

use std::cell::Cell;

use anyhow::bail;

use crate::{
    api::{
        AgentEvent, ChatRequest, ClaudeApi, StreamCallbacks,
        protocol::{ContentBlock, Message, Role},
    },
    tools::ToolSet,
};

const DEFAULT_SYSTEM: &str = "You are Claude Code, a coding agent. Use the provided tools to \
                              complete the user's task, then reply with a concise final answer.";

/// Budget and framing for one task run.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Maximum model turns before the loop is aborted.
    pub max_turns: usize,
    pub system: String,
    pub max_tokens: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns: 10,
            system: DEFAULT_SYSTEM.to_string(),
            max_tokens: 4096,
        }
    }
}

/// One tool invocation recorded during a task run.
#[derive(Debug, Clone)]
pub struct ToolLogEntry {
    pub name: String,
    pub result: String,
    pub is_error: bool,
}

/// Observable outcome of a completed task.
#[derive(Debug, Clone)]
pub struct AgentOutcome {
    pub final_text: String,
    /// Model turns consumed (1 for a direct answer).
    pub turns: usize,
    pub tool_log: Vec<ToolLogEntry>,
}

/// UI hooks forwarded while a task runs.
pub struct AgentCallbacks<'a> {
    pub on_event: &'a mut dyn FnMut(AgentEvent),
    /// Shared cancel flag: set from the UI thread context (or test) to abort
    /// between turns and inside streaming transports.
    pub cancelled: &'a Cell<bool>,
}

/// Run one task to completion without streaming.
pub fn run_task(
    api: &mut dyn ClaudeApi,
    tools: &ToolSet,
    config: &AgentConfig,
    prompt: &str,
) -> anyhow::Result<AgentOutcome> {
    let mut noop = |_event: AgentEvent| {};
    let cancelled = Cell::new(false);
    let mut callbacks = AgentCallbacks {
        on_event: &mut noop,
        cancelled: &cancelled,
    };
    run_inner(api, tools, config, prompt, false, &mut callbacks)
}

/// Run one task while forwarding text deltas and idle ticks to `callbacks`.
pub fn run_task_streaming(
    api: &mut dyn ClaudeApi,
    tools: &ToolSet,
    config: &AgentConfig,
    prompt: &str,
    callbacks: &mut AgentCallbacks<'_>,
) -> anyhow::Result<AgentOutcome> {
    run_inner(api, tools, config, prompt, true, callbacks)
}

fn run_inner(
    api: &mut dyn ClaudeApi,
    tools: &ToolSet,
    config: &AgentConfig,
    prompt: &str,
    streaming: bool,
    callbacks: &mut AgentCallbacks<'_>,
) -> anyhow::Result<AgentOutcome> {
    let specs = tools.specs();
    let mut messages = vec![Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: prompt.to_string(),
        }],
    }];
    let mut tool_log = Vec::new();

    for turn in 1..=config.max_turns {
        if callbacks.cancelled.get() {
            bail!("cancelled by user");
        }

        let request = ChatRequest {
            system: config.system.clone(),
            messages: messages.clone(),
            tools: specs.clone(),
            max_tokens: config.max_tokens,
        };

        let response = if streaming {
            let mut stream_callbacks = StreamCallbacks {
                on_event: &mut *callbacks.on_event,
                cancelled: callbacks.cancelled,
            };
            api.stream(&request, &mut stream_callbacks)?
        } else {
            api.complete(&request)?
        };

        let tool_uses = response.tool_uses();
        if tool_uses.is_empty() {
            return Ok(AgentOutcome {
                final_text: response.text(),
                turns: turn,
                tool_log,
            });
        }

        messages.push(Message {
            role: Role::Assistant,
            content: response.content,
        });

        let mut results = Vec::new();
        for tool_use in &tool_uses {
            let (result, is_error) = match tools.execute_with_tick(
                &tool_use.name,
                &tool_use.input,
                Some(&mut *callbacks.on_event),
            ) {
                Ok(text) => (text, false),
                Err(error) => (format!("{error:#}"), true),
            };
            tool_log.push(ToolLogEntry {
                name: tool_use.name.clone(),
                result: result.clone(),
                is_error,
            });
            results.push(ContentBlock::ToolResult {
                tool_use_id: tool_use.id.clone(),
                content: result,
                is_error,
            });
        }
        messages.push(Message {
            role: Role::User,
            content: results,
        });
    }

    bail!("agent exceeded max turns ({})", config.max_turns)
}
