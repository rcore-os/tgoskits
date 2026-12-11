use std::{
    fs,
    sync::{Arc, Mutex},
};

use mock_anthropic::{MockReply, MockServer, ToolCall, ToolResult, json, run_claw};

const PROMPT: &str =
    "Search the example source directory for harness_search_marker with line numbers.";
const CALL_ID: &str = "workflow_search";
const MATCH_PATH: &str = "/tmp/work/search-example/src/main.rs";
const EXPECTED_LINE: &str =
    "/tmp/work/search-example/src/main.rs:2:    let harness_search_marker = 42;";

pub fn run() -> Result<(), String> {
    fs::create_dir_all("/tmp/work/search-example/src")
        .and_then(|()| {
            fs::write(
                MATCH_PATH,
                "fn main() {\n    let harness_search_marker = 42;\n}\n",
            )
        })
        .and_then(|()| {
            fs::write(
                "/tmp/work/search-example/src/other.rs",
                "const MARKER: u32 = 7;\n",
            )
        })
        .map_err(|error| format!("prepare search fixture: {error}"))?;

    let outcome = Arc::new(Mutex::new(None));
    let observed = Arc::clone(&outcome);
    let server = MockServer::start(move |request| {
        if request.user_prompt == PROMPT && request.tool_results.is_empty() {
            return MockReply::Tools(vec![ToolCall {
                id: CALL_ID.into(),
                name: "grep_search".into(),
                input_json: r#"{"pattern":"harness_search_marker","path":"search-example","output_mode":"content","-n":true}"#.into(),
            }]);
        }

        let result = match request.tool_results.as_slice() {
            [result] if request.user_prompt == PROMPT => check_result(result),
            _ => Err("unexpected search tool transcript".into()),
        };
        let reply = match &result {
            Ok(()) => "Search result verified.".into(),
            Err(error) => format!("ERROR: {error}"),
        };
        *observed.lock().expect("search result lock") = Some(result);
        MockReply::Text(reply)
    })
    .map_err(|error| format!("start search mock: {error}"))?;

    println!("=== Project: search source with line numbers ===");
    let run = run_claw(
        Some(&server),
        120,
        &["--allowedTools", "grep_search", "prompt", PROMPT],
    );
    if run.exit_code != 0 {
        return Err(format!("search Harness exited with {}", run.exit_code));
    }
    outcome
        .lock()
        .expect("search result lock")
        .take()
        .ok_or("missing search tool result")??;
    println!("HARNESS_CODE_SEARCH_PASSED");
    Ok(())
}

fn check_result(result: &ToolResult) -> Result<(), String> {
    if result.tool_use_id != CALL_ID || result.is_error {
        return Err(format!(
            "unexpected or failed search tool result: {}",
            result.content
        ));
    }
    let output =
        json::parse(&result.content).map_err(|error| format!("search result JSON: {error}"))?;
    let line = output.get("content").and_then(json::Json::as_str);
    let files = output.get("filenames").and_then(json::Json::as_arr);
    if line != Some(EXPECTED_LINE)
        || !matches!(files, Some([file]) if file.as_str() == Some(MATCH_PATH))
    {
        return Err(format!(
            "incorrect search file, line number, or content: {}",
            result.content
        ));
    }
    Ok(())
}
