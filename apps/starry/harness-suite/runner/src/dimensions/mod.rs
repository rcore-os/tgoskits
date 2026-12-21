//! The six-dimension scenario set.
//!
//! Dimensions are pure scenarios: each scripts protocol-neutral replies through
//! [`crate::core::Dimension::script`] and asserts real side effects. They never
//! branch on the harness id; tool names come from the adapter manifest.

pub mod d1_fs;
pub mod d2_shell;
pub mod d3_search;
pub mod d4_git;
pub mod d5_net;

use crate::{
    adapter::manifest::AgentManifest,
    core::dimension::Dimension,
    mock::json::Json,
    protocol::{MockReply, ModelRequest},
};

/// All implemented dimensions, in suite order (D1..D6 as they land).
pub fn all() -> Vec<Box<dyn Dimension>> {
    vec![
        Box::new(d1_fs::D1Fs),
        Box::new(d2_shell::D2Shell),
        Box::new(d3_search::D3Search),
        Box::new(d4_git::D4Git),
        Box::new(d5_net::D5Net::default()),
    ]
}

/// Resolve a manifest tool key (e.g. `write`) to the harness tool name.
///
/// [`crate::core::runner::run_dimension`] skips dimensions whose required keys
/// are missing, so the fallback only guards direct `script` calls.
fn tool_name(manifest: &AgentManifest, key: &str) -> String {
    manifest
        .tools
        .get(key)
        .and_then(|spec| spec.as_ref())
        .map(|spec| spec.name.clone())
        .unwrap_or_else(|| key.to_string())
}

/// Build a JSON object string for a tool call input. Values are strings.
fn json_input(pairs: &[(&str, &str)]) -> String {
    Json::Obj(
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), Json::Str((*value).to_string())))
            .collect(),
    )
    .to_compact_string()
}

/// Check that the harness reported exactly the expected tool result, cleanly.
///
/// Every scenario emits one tool call per round, so the next request must
/// carry exactly one result whose id matches and whose `is_error` is false.
/// A mismatch means the harness skipped, reordered or failed a tool and the
/// scenario can no longer prove anything; scripts abort with [`failure_reply`].
fn check_tool_result(request: &ModelRequest, expected_id: &str) -> Result<(), String> {
    if request.tool_results.len() != 1 {
        return Err(format!(
            "expected exactly one tool result for `{expected_id}`, got {}",
            request.tool_results.len()
        ));
    }
    let result = &request.tool_results[0];
    if result.id != expected_id {
        return Err(format!(
            "expected tool result id `{expected_id}`, got `{}`",
            result.id
        ));
    }
    if result.is_error {
        return Err(format!(
            "tool `{expected_id}` reported an error: {}",
            summarize(&result.content)
        ));
    }
    Ok(())
}

/// Reply text that aborts a scenario. It never contains the success marker, so
/// a harness that skipped a tool cannot reach `PASS`.
fn failure_reply(prefix: &str, reason: &str) -> MockReply {
    MockReply::Text(format!("{prefix}: {reason}"))
}

/// Accept a terminal marker only when the session stdout carries it without
/// the scenario's abort text.
///
/// A harness may echo tool result content to stdout; without this guard a
/// decoy string inside a tool result could satisfy the marker, or an echoed
/// abort text could mask a failure. Abort text always wins.
fn check_terminal_marker(stdout: &str, marker: &str, failure_prefix: &str) -> Result<(), String> {
    if stdout.contains(failure_prefix) {
        return Err(format!(
            "agent stdout contains the abort text `{failure_prefix}`; refusing the `{marker}` \
             marker"
        ));
    }
    if !stdout.contains(marker) {
        let mut problem = format!("agent stdout missing `{marker}` marker");
        if !stdout.trim().is_empty() {
            problem.push_str("; stdout: ");
            problem.push_str(stdout.trim());
        }
        return Err(problem);
    }
    Ok(())
}

/// Flatten a tool result body to one short line for the abort message.
fn summarize(content: &str) -> String {
    let flattened = content.trim().replace(['\n', '\r'], " ");
    const LIMIT: usize = 160;
    if flattened.chars().count() > LIMIT {
        let mut short: String = flattened.chars().take(LIMIT).collect();
        short.push_str("...");
        short
    } else {
        flattened
    }
}

/// Append a failed session's captured output to a diagnostic detail.
fn append_session_output(detail: &mut String, outcome: &crate::core::SessionOutcome) {
    let stdout = outcome.stdout.trim();
    let stderr = outcome.stderr.trim();
    if !stdout.is_empty() {
        detail.push_str("; stdout: ");
        detail.push_str(stdout);
    }
    if !stderr.is_empty() {
        detail.push_str("; stderr: ");
        detail.push_str(stderr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolResult;

    fn request(results: Vec<ToolResult>) -> ModelRequest {
        ModelRequest {
            tool_results: results,
            ..ModelRequest::default()
        }
    }

    #[test]
    fn json_input_escapes_newlines_and_unicode() {
        assert_eq!(
            json_input(&[("path", "d1.txt"), ("new", "你好\n")]),
            r#"{"path":"d1.txt","new":"你好\n"}"#
        );
    }

    #[test]
    fn check_tool_result_accepts_one_clean_expected_id() {
        let ok = request(vec![ToolResult {
            id: "d1-1".into(),
            content: "wrote".into(),
            is_error: false,
        }]);
        assert!(check_tool_result(&ok, "d1-1").is_ok());
    }

    #[test]
    fn check_tool_result_rejects_missing_extra_wrong_and_error_results() {
        let missing = request(Vec::new());
        assert!(
            check_tool_result(&missing, "d1-1")
                .unwrap_err()
                .contains("exactly one")
        );

        let extra = request(vec![
            ToolResult {
                id: "d1-1".into(),
                content: "ok".into(),
                is_error: false,
            },
            ToolResult {
                id: "d1-2".into(),
                content: "ok".into(),
                is_error: false,
            },
        ]);
        assert!(
            check_tool_result(&extra, "d1-1")
                .unwrap_err()
                .contains("exactly one")
        );

        let wrong = request(vec![ToolResult {
            id: "d1-9".into(),
            content: "ok".into(),
            is_error: false,
        }]);
        assert!(
            check_tool_result(&wrong, "d1-1")
                .unwrap_err()
                .contains("d1-9")
        );

        let failed = request(vec![ToolResult {
            id: "d1-1".into(),
            content: "read boom\nsecond line".into(),
            is_error: true,
        }]);
        let err = check_tool_result(&failed, "d1-1").unwrap_err();
        assert!(err.contains("reported an error"), "{err}");
        assert!(err.contains("read boom second line"), "{err}");
    }

    #[test]
    fn check_terminal_marker_rejects_missing_or_aborted_stdout() {
        assert!(check_terminal_marker("clean d3 done", "d3 done", "d3 script failure").is_ok());

        let missing =
            check_terminal_marker("nothing here", "d3 done", "d3 script failure").unwrap_err();
        assert!(missing.contains("missing `d3 done` marker"), "{missing}");

        let abort =
            check_terminal_marker("d3 script failure: boom", "d3 done", "d3 script failure")
                .unwrap_err();
        assert!(abort.contains("abort text"), "{abort}");

        // Abort text wins even when the marker is also present.
        let both = check_terminal_marker(
            "d3 script failure: boom then d3 done",
            "d3 done",
            "d3 script failure",
        )
        .unwrap_err();
        assert!(both.contains("abort text"), "{both}");
    }

    #[test]
    fn failure_reply_never_contains_a_success_marker() {
        match failure_reply("d1 script failure", "boom") {
            MockReply::Text(text) => {
                assert_eq!(text, "d1 script failure: boom");
                assert!(!text.contains("d1 done"));
            }
            other => panic!("expected text reply, got {other:?}"),
        }
    }
}
