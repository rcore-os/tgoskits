//! Agent task loop and conversation history persistence.
//!
//! The agent runs entirely against the mock API: fixed replies drive the
//! tool loop deterministically on both Linux and StarryOS.

use std::{fs, path::Path};

use claude_code::{
    agent::{AgentCallbacks, AgentConfig, run_task, run_task_streaming},
    api::{
        AgentEvent, ClaudeApi,
        mock::{MockApi, MockReply},
        protocol::ToolSpec,
    },
    history::{HistoryEntry, append as history_append, load as history_load},
    tools::ToolSet,
};
use serde_json::json;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("claude-code-agent-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn config(max_turns: usize) -> AgentConfig {
    AgentConfig {
        max_turns,
        ..AgentConfig::default()
    }
}

#[test]
fn agent_single_text_turn_returns_final_text() {
    let dir = temp_dir("text-only");
    let tools = ToolSet::new(&dir);
    let mut api = MockApi::fixed_text("all done");

    let outcome =
        run_task(&mut api, &tools, &config(5), "say something").expect("task should finish");
    assert_eq!(outcome.final_text, "all done");
    assert_eq!(outcome.turns, 1);
    assert!(outcome.tool_log.is_empty());
}

#[test]
fn agent_executes_tool_use_then_returns_final_text() {
    let dir = temp_dir("tool-loop");
    let tools = ToolSet::new(&dir);
    let mut api = MockApi::scripted([
        MockReply::ToolUse {
            id: "toolu_1".into(),
            name: "write_file".into(),
            input: json!({"path": "result.txt", "content": "written-by-tool"}),
        },
        MockReply::Text("file created".into()),
    ]);

    let outcome = run_task(&mut api, &tools, &config(5), "create the file").expect("task");

    assert_eq!(outcome.final_text, "file created");
    assert_eq!(outcome.turns, 2);
    assert_eq!(outcome.tool_log.len(), 1);
    assert!(!outcome.tool_log[0].is_error);
    let written = fs::read_to_string(dir.join("result.txt")).expect("tool should write file");
    assert_eq!(written, "written-by-tool");
}

#[test]
fn agent_forwards_tool_errors_without_aborting_the_task() {
    let dir = temp_dir("tool-error");
    let tools = ToolSet::new(&dir);
    let mut api = MockApi::scripted([
        MockReply::ToolUse {
            id: "toolu_err".into(),
            name: "read_file".into(),
            input: json!({"path": "missing.txt"}),
        },
        MockReply::Text("handled the failure".into()),
    ]);

    let outcome = run_task(&mut api, &tools, &config(5), "read it").expect("task");

    assert_eq!(outcome.final_text, "handled the failure");
    assert_eq!(outcome.tool_log.len(), 1);
    assert!(
        outcome.tool_log[0].is_error,
        "missing file must be an error result"
    );
    assert!(
        outcome.tool_log[0].result.contains("missing.txt"),
        "error text should name the file: {}",
        outcome.tool_log[0].result
    );
}

#[test]
fn agent_max_turns_exceeded_is_an_error() {
    let dir = temp_dir("max-turns");
    let tools = ToolSet::new(&dir);
    // One tool request but no budget for the follow-up turn.
    let mut api = MockApi::scripted([MockReply::ToolUse {
        id: "toolu_loop".into(),
        name: "run_shell".into(),
        input: json!({"command": "echo loop"}),
    }]);

    let err =
        run_task(&mut api, &tools, &config(1), "keep going").expect_err("max turns must fail");
    assert!(
        format!("{err:#}").contains("max turns"),
        "error should mention the budget: {err:#}"
    );
}

#[test]
fn agent_api_failure_surfaces_as_error() {
    let dir = temp_dir("api-fail");
    let tools = ToolSet::new(&dir);
    let mut api = MockApi::scripted([MockReply::Failure("backend exploded".into())]);

    let err = run_task(&mut api, &tools, &config(3), "go").expect_err("failure must fail");
    assert!(format!("{err:#}").contains("backend exploded"));
}

#[test]
fn agent_exhausted_mock_script_surfaces_as_error() {
    let dir = temp_dir("exhausted");
    let tools = ToolSet::new(&dir);
    // Tool requested but no scripted follow-up reply.
    let mut api = MockApi::scripted([MockReply::ToolUse {
        id: "toolu_x".into(),
        name: "run_shell".into(),
        input: json!({"command": "true"}),
    }]);

    let err = run_task(&mut api, &tools, &config(5), "go").expect_err("exhaustion must fail");
    assert!(format!("{err:#}").contains("exhausted"));
}

#[test]
fn agent_streaming_forwards_text_deltas_and_final_text() {
    let dir = temp_dir("stream");
    let tools = ToolSet::new(&dir);
    let mut api = MockApi::fixed_text("streamed-text");

    let mut deltas: Vec<String> = Vec::new();
    let mut ticks = 0usize;
    let cancelled = std::cell::Cell::new(false);
    let mut callbacks = AgentCallbacks {
        on_event: &mut |event| match event {
            AgentEvent::Text(text) => deltas.push(text),
            AgentEvent::Tick => ticks += 1,
        },
        cancelled: &cancelled,
    };
    let outcome = run_task_streaming(
        &mut api,
        &tools,
        &config(5),
        "stream please",
        &mut callbacks,
    )
    .expect("task");

    assert_eq!(outcome.final_text, "streamed-text");
    assert!(!deltas.is_empty(), "deltas must be forwarded");
    assert_eq!(deltas.concat(), "streamed-text");
    assert!(ticks > 0, "ticks must be forwarded for UI pumping");
}

#[test]
fn agent_streaming_still_executes_tool_loops() {
    let dir = temp_dir("stream-tool");
    let tools = ToolSet::new(&dir);
    let mut api = MockApi::scripted([
        MockReply::ToolUse {
            id: "toolu_s".into(),
            name: "write_file".into(),
            input: json!({"path": "streamed.txt", "content": "via-stream"}),
        },
        MockReply::Text("stream complete".into()),
    ]);

    let mut ticks = 0usize;
    let cancelled = std::cell::Cell::new(false);
    let mut callbacks = AgentCallbacks {
        on_event: &mut |event| {
            if matches!(event, AgentEvent::Tick) {
                ticks += 1;
            }
        },
        cancelled: &cancelled,
    };
    let outcome =
        run_task_streaming(&mut api, &tools, &config(5), "do it", &mut callbacks).expect("task");

    assert_eq!(outcome.final_text, "stream complete");
    let written = fs::read_to_string(dir.join("streamed.txt")).expect("file");
    assert_eq!(written, "via-stream");
    assert!(ticks > 0);
}

#[test]
fn tool_specs_cover_every_dispatchable_tool() {
    let tools = ToolSet::new(temp_dir("specs"));
    let declared = tools.specs();
    let specs: Vec<&str> = declared
        .iter()
        .map(|spec: &ToolSpec| spec.name.as_str())
        .collect();
    assert_eq!(specs, vec!["read_file", "write_file", "run_shell", "git"]);
    for spec in &declared {
        assert_eq!(spec.input_schema["type"], "object", "{} schema", spec.name);
        assert!(
            !spec.description.is_empty(),
            "{} needs a description",
            spec.name
        );
    }
}

// --- history ----------------------------------------------------------------

#[test]
fn history_append_then_load_roundtrips_entries() {
    let dir = temp_dir("history");
    let path = dir.join("session.jsonl");

    let entries = [
        HistoryEntry {
            role: "user".into(),
            text: "first prompt".into(),
            ts_unix_ms: 1,
        },
        HistoryEntry {
            role: "assistant".into(),
            text: "first answer".into(),
            ts_unix_ms: 2,
        },
    ];
    for entry in &entries {
        history_append(&path, entry).expect("append");
    }

    let loaded = history_load(&path).expect("load");
    assert_eq!(loaded, entries);
}

#[test]
fn history_load_missing_file_returns_empty() {
    let dir = temp_dir("history-missing");
    let loaded = history_load(&dir.join("absent.jsonl")).expect("missing is empty");
    assert!(loaded.is_empty());
}

#[test]
fn history_file_is_line_delimited_json() {
    let dir = temp_dir("history-jsonl");
    let path = dir.join("session.jsonl");
    history_append(
        &path,
        &HistoryEntry {
            role: "user".into(),
            text: "line one".into(),
            ts_unix_ms: 10,
        },
    )
    .expect("append");
    history_append(
        &path,
        &HistoryEntry {
            role: "assistant".into(),
            text: "line two".into(),
            ts_unix_ms: 20,
        },
    )
    .expect("append");

    let content = fs::read_to_string(&path).expect("read file");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "each entry is its own JSON line: {content}");
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line).expect("line parses alone");
        assert!(value.get("role").is_some());
        assert!(value.get("text").is_some());
        assert!(value.get("ts_unix_ms").is_some());
    }
}

#[test]
fn history_append_creates_parent_directories() {
    let dir = temp_dir("history-nested");
    let path = dir.join("nested/dir/session.jsonl");
    history_append(
        &path,
        &HistoryEntry {
            role: "user".into(),
            text: "x".into(),
            ts_unix_ms: 1,
        },
    )
    .expect("append creates dirs");
    assert!(Path::new(&path).is_file());
}

#[test]
fn history_load_reports_corrupt_lines_with_position() {
    let dir = temp_dir("history-corrupt");
    let path = dir.join("session.jsonl");
    fs::write(
        &path,
        "{\"role\":\"user\",\"text\":\"ok\",\"ts_unix_ms\":1}\nnot-json\n",
    )
    .expect("write");

    let err = history_load(&path).expect_err("corrupt line must fail");
    let text = format!("{err:#}");
    assert!(text.contains('2'), "error should point at line 2: {text}");
}

// The ClaudeApi import is used to document that agent tests speak the trait.
#[allow(dead_code)]
fn _assert_api_object_safe(_: &mut dyn ClaudeApi) {}
