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

/// Check that the harness reported the expected tool result, cleanly, and
/// return it.
///
/// Scenarios tag every call `<scenario>-<round>` and emit one call per round.
/// Real agents re-list earlier results — the Anthropic message history and the
/// Responses `input` list are both cumulative — so a request may carry more
/// than one result. That is tolerated as noise; what matters is that the
/// expected id is present and clean and that every id belongs to a call this
/// script already issued. A foreign id means the harness ran a tool nobody
/// asked for; a missing or failed result means it skipped, reordered or broke
/// a call. Either way the scenario can prove nothing and scripts abort with
/// [`failure_reply`].
fn check_tool_result<'a>(
    request: &'a ModelRequest,
    expected_id: &str,
) -> Result<&'a crate::protocol::ToolResult, String> {
    let Some((prefix, round)) = split_call_id(expected_id) else {
        return Err(format!(
            "tool call id `{expected_id}` is not in the <scenario>-<round> form"
        ));
    };
    let mut expected = None;
    for result in &request.tool_results {
        let Some((seen_prefix, seen_round)) = split_call_id(&result.id) else {
            return Err(format!("tool result id `{}` is malformed", result.id));
        };
        if seen_prefix != prefix || seen_round > round {
            return Err(format!(
                "expected tool result id `{expected_id}`, got unexpected `{}` (this script only \
                 issued {prefix}-1..{expected_id})",
                result.id
            ));
        }
        if result.is_error {
            return Err(format!(
                "tool `{}` reported an error: {}",
                result.id,
                summarize(&result.content)
            ));
        }
        if result.id == expected_id {
            expected = Some(result);
        }
    }
    expected.ok_or_else(|| {
        let got: Vec<&str> = request
            .tool_results
            .iter()
            .map(|result| result.id.as_str())
            .collect();
        format!(
            "tool result for `{expected_id}` is missing; got [{}]",
            got.join(", ")
        )
    })
}

/// Split a `<scenario>-<round>` tool call id into its prefix and round number.
fn split_call_id(id: &str) -> Option<(&str, usize)> {
    let (prefix, round) = id.rsplit_once('-')?;
    let round: usize = round.parse().ok()?;
    if prefix.is_empty() || round == 0 {
        return None;
    }
    Some((prefix, round))
}

/// Content of the expected tool result, for scripts that inspect tool output.
/// Call [`check_tool_result`] first; a missing id yields empty content.
fn expected_content(request: &ModelRequest, expected_id: &str) -> String {
    request
        .tool_results
        .iter()
        .find(|result| result.id == expected_id)
        .map(|result| result.content.clone())
        .unwrap_or_default()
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
    fn check_tool_result_accepts_relit_history_beside_the_expected_result() {
        // Real agents re-list earlier tool results in every request (the
        // Anthropic message history and the Responses `input` list are both
        // cumulative). Old ids are noise, not a failure.
        let history = request(vec![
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
        let checked = check_tool_result(&history, "d1-2").expect("history must be tolerated");
        assert_eq!(checked.id, "d1-2");
    }

    #[test]
    fn check_tool_result_rejects_missing_foreign_future_and_error_results() {
        let missing = request(Vec::new());
        assert!(
            check_tool_result(&missing, "d1-1")
                .unwrap_err()
                .contains("d1-1")
        );

        // A tool call the script never issued (the agent added one itself).
        let foreign = request(vec![
            ToolResult {
                id: "d1-1".into(),
                content: "ok".into(),
                is_error: false,
            },
            ToolResult {
                id: "toolu_extra".into(),
                content: "ok".into(),
                is_error: false,
            },
        ]);
        assert!(
            check_tool_result(&foreign, "d1-1")
                .unwrap_err()
                .contains("toolu_extra")
        );

        // A not-yet-issued id means the harness reordered or invented calls.
        let future = request(vec![ToolResult {
            id: "d1-2".into(),
            content: "ok".into(),
            is_error: false,
        }]);
        assert!(
            check_tool_result(&future, "d1-1")
                .unwrap_err()
                .contains("d1-2")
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
