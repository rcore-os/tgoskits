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
pub mod d6_ui;

use crate::{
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
        Box::new(d6_ui::D6Ui),
    ]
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
/// than one result and the same history may come back in the next request.
/// Re-listing across requests is noise and fine; within a single request every
/// id must be the canonical string of a call this script issued and must appear
/// at most once. A foreign or pseudo-history id (`d3-01`) means the harness
/// invented calls; a duplicated id means it answered one call twice and the
/// suite cannot tell which answer stands; a missing or failed result means it
/// skipped, reordered or broke a call. Either way the scenario can prove
/// nothing and scripts abort with [`failure_reply`].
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
    for (index, result) in request.tool_results.iter().enumerate() {
        let Some((seen_prefix, seen_round)) = split_call_id(&result.id) else {
            return Err(format!("tool result id `{}` is malformed", result.id));
        };
        // Canonical ids only: `d3-1`, never `d3-01`. A pseudo-history id that
        // merely parses as an issued round must not pass as re-listing.
        if result.id != format!("{seen_prefix}-{seen_round}") {
            return Err(format!(
                "tool result id `{}` is not canonical; this script only issues \
                 `{seen_prefix}-{seen_round}` style ids",
                result.id
            ));
        }
        if seen_prefix != prefix || seen_round > round {
            return Err(format!(
                "expected tool result id `{expected_id}`, got unexpected `{}` (this script only \
                 issued {prefix}-1..{expected_id})",
                result.id
            ));
        }
        if let Some(previous) = request.tool_results[..index]
            .iter()
            .find(|previous| previous.id == result.id)
        {
            let conflict = previous.content != result.content || previous.is_error != result.is_error;
            return Err(format!(
                "tool result id `{}` is listed twice in one request{}",
                result.id,
                if conflict {
                    " with conflicting content"
                } else {
                    ""
                }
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
    use crate::protocol::{ModelProtocol, ToolResult};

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
    fn check_tool_result_rejects_duplicate_ids_in_one_request() {
        // Same id answered twice in one request: correct hit first + decoy
        // second, and the reverse. Neither order may be accepted — the suite
        // cannot tell which answer stands, so nothing can be proven.
        let hit = "the one true hit line";
        let decoy = "the one true hit line\n./decoy.rs:1:noise";
        for contents in [[hit, decoy], [decoy, hit]] {
            let results = contents
                .iter()
                .map(|content| ToolResult {
                    id: "d1-1".into(),
                    content: (*content).into(),
                    is_error: false,
                })
                .collect();
            let err = check_tool_result(&request(results), "d1-1").unwrap_err();
            assert!(err.contains("listed twice"), "{err}");
        }
    }

    #[test]
    fn check_tool_result_rejects_pseudo_history_ids() {
        // `d1-01` parses as an issued round but was never issued; it must not
        // pass as a re-listed history item beside the real `d1-1`.
        let pseudo = request(vec![
            ToolResult {
                id: "d1-01".into(),
                content: "ok".into(),
                is_error: false,
            },
            ToolResult {
                id: "d1-1".into(),
                content: "ok".into(),
                is_error: false,
            },
        ]);
        let err = check_tool_result(&pseudo, "d1-1").unwrap_err();
        assert!(err.contains("d1-01"), "{err}");
    }

    #[test]
    fn duplicate_relisting_is_rejected_through_the_parse_entry() {
        // Regression through the production parse entry: the Anthropic parse
        // must carry both listings of the same id into the request unchanged
        // (no silent retain-last), so check_tool_result rules on the
        // contradiction — not the parse picking a winner.
        let body = r#"{
            "stream": true,
            "tools": [],
            "messages": [
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "d1-1", "content": "the one true hit line", "is_error": false},
                    {"type": "tool_result", "tool_use_id": "d1-1", "content": "the one true hit line\n./decoy.rs:1:noise", "is_error": false}
                ]}
            ]
        }"#;
        let req = crate::mock::http::HttpRequest {
            method: "POST".into(),
            path: "/v1/messages".into(),
            headers: [
                ("x-api-key".to_string(), "test".to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ]
            .into_iter()
            .collect(),
            body: body.as_bytes().to_vec(),
        };
        let parsed = crate::protocol::anthropic::AnthProtocol
            .parse(&req)
            .expect("request parses");
        assert_eq!(
            parsed.tool_results.len(),
            2,
            "the parse must not silently drop a duplicate listing"
        );
        let err = check_tool_result(&parsed, "d1-1").unwrap_err();
        assert!(err.contains("listed twice"), "{err}");
    }

    #[test]
    fn check_tool_result_accepts_multi_round_relisting_across_requests() {
        // History re-listing stays legal: rounds 1..=3 answered in sequence,
        // each request carrying the older results beside the new one.
        for round in 1..=3usize {
            let results = (1..=round)
                .map(|seen| ToolResult {
                    id: format!("d1-{seen}"),
                    content: "ok".into(),
                    is_error: false,
                })
                .collect();
            let expected = format!("d1-{round}");
            let request = request(results);
            let checked = check_tool_result(&request, &expected)
                .unwrap_or_else(|err| panic!("round {round} must be accepted: {err}"));
            assert_eq!(checked.id, expected);
        }
    }

    #[test]
    fn error_results_never_produce_a_success_marker() {
        // A failing tool report must abort the scenario through `failure_reply`,
        // which carries no success marker (verified below) — so an error can
        // never be laundered into a PASS.
        let failed = request(vec![ToolResult {
            id: "d1-1".into(),
            content: "boom".into(),
            is_error: true,
        }]);
        assert!(check_tool_result(&failed, "d1-1").is_err());
        match failure_reply("d1 script failure", "tool `d1-1` reported an error") {
            MockReply::Text(text) => assert!(!text.contains("d1 done"), "{text}"),
            other => panic!("expected text reply, got {other:?}"),
        }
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

/// Payload-amplification knob (stress: bigger loads, same assertions).
/// `HARNESS_STRESS_KIB` kibibytes of `x` padding are appended after each
/// scenario's fixed payload; 0 keeps every script byte-identical to an
/// unstressed run.
pub fn stress_kib() -> usize {
    stress_kib_from(&std::env::var("HARNESS_STRESS_KIB").unwrap_or_default())
}

/// Parse the knob's value: anything unparseable means 0 (no stress).
pub fn stress_kib_from(value: &str) -> usize {
    value.trim().parse().unwrap_or(0)
}

/// `base` followed by `kib` KiB of `x` padding.
pub fn padded_payload(base: &str, kib: usize) -> String {
    let mut out = String::with_capacity(base.len() + kib.saturating_mul(1024));
    out.push_str(base);
    for _ in 0..kib.saturating_mul(1024) {
        out.push('x');
    }
    out
}

/// Detail-message view of a payload: full debug while small, a head plus a
/// byte count once the stress knob makes it huge.
pub fn describe_payload(payload: &str) -> String {
    if payload.len() <= 64 {
        return format!("{payload:?}");
    }
    let head: String = payload.chars().take(24).collect();
    format!("{head:?}…(+{} more bytes)", payload.len() - head.len())
}

#[cfg(test)]
mod stress_tests {
    use super::*;

    #[test]
    fn stress_kib_parses_plain_numbers_and_ignores_garbage() {
        assert_eq!(stress_kib_from("4"), 4);
        assert_eq!(stress_kib_from(" 8 "), 8);
        assert_eq!(stress_kib_from(""), 0);
        assert_eq!(stress_kib_from("abc"), 0);
    }

    #[test]
    fn padded_payload_extends_the_base_without_touching_it() {
        assert_eq!(padded_payload("你好", 0), "你好");
        let big = padded_payload("payload", 2);
        assert!(big.starts_with("payload"));
        assert_eq!(big.len(), "payload".len() + 2 * 1024);
    }

    #[test]
    fn describe_payload_caps_the_detail_size() {
        assert_eq!(describe_payload("你好\n"), "\"你好\\n\"");
        let huge = padded_payload("payload", 4);
        let described = describe_payload(&huge);
        assert!(described.ends_with("more bytes)"), "{described}");
        assert!(described.len() < 120, "{described}");
    }
}
