//! D1_FS: write a multi-line file, read it, edit it, read it again.
//!
//! The mock scripts four tool rounds and verifies that each following request
//! carries exactly the previous call's id with `is_error=false`. A skipped,
//! reordered or failed tool aborts the script and replaces the remaining
//! replies with a failure text, so the success marker can never be printed.
//! The real assertion is still the final bytes on disk.

use crate::{
    adapter::manifest::AgentManifest,
    core::{
        assert::assert_file_bytes,
        dimension::{DimCtx, DimResult, Dimension},
    },
    dimensions::{
        append_session_output, check_terminal_marker, check_tool_result, describe_payload,
        failure_reply, json_input, padded_payload, stress_kib,
    },
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// Content written in round 0 and replaced in round 2.
const CONTENT: &str = "你好";
/// Distinctive terminal reply the harness must print for a `PASS`.
const D1_DONE: &str = "d1 done";
/// Prefix of every abort reply.
const FAILURE_PREFIX: &str = "d1 script failure";
/// Number of tool rounds before the terminal text.
const TOOL_ROUNDS: usize = 4;

pub struct D1Fs;

impl Dimension for D1Fs {
    fn id(&self) -> &'static str {
        "D1_FS"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        &["write", "read", "edit"]
    }

    fn script(
        &self,
        _manifest: &AgentManifest,
    ) -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send> {
        let (content, edited) = payloads(stress_kib());
        let mut step = 0usize;
        let mut failure: Option<String> = None;

        Box::new(move |request: &ModelRequest| {
            if let Some(reason) = &failure {
                return failure_reply(FAILURE_PREFIX, reason);
            }

            if step == 0 {
                if !request.tool_results.is_empty() {
                    let reason = format!(
                        "expected no tool results on the first request, got {}",
                        request.tool_results.len()
                    );
                    failure = Some(reason.clone());
                    return failure_reply(FAILURE_PREFIX, &reason);
                }
            } else if step > TOOL_ROUNDS {
                let reason = "unexpected request after the final text".to_string();
                failure = Some(reason.clone());
                return failure_reply(FAILURE_PREFIX, &reason);
            } else {
                // Round `step` must answer the call emitted in the previous round.
                let expected = format!("d1-{step}");
                if let Err(reason) = check_tool_result(request, &expected) {
                    failure = Some(reason.clone());
                    return failure_reply(FAILURE_PREFIX, &reason);
                }
            }

            match step {
                0 => {
                    step = 1;
                    MockReply::Tools(vec![ToolCall {
                        id: "d1-1".into(),
                        name: "write".into(),
                        input_json: json_input(&[("path", "d1.txt"), ("content", content.as_str())]),
                    }])
                }
                1 => {
                    step = 2;
                    MockReply::Tools(vec![ToolCall {
                        id: "d1-2".into(),
                        name: "read".into(),
                        input_json: json_input(&[("path", "d1.txt")]),
                    }])
                }
                2 => {
                    step = 3;
                    MockReply::Tools(vec![ToolCall {
                        id: "d1-3".into(),
                        name: "edit".into(),
                        input_json: json_input(&[
                            ("path", "d1.txt"),
                            ("old", content.as_str()),
                            ("new", edited.as_str()),
                        ]),
                    }])
                }
                3 => {
                    step = 4;
                    MockReply::Tools(vec![ToolCall {
                        id: "d1-4".into(),
                        name: "read".into(),
                        input_json: json_input(&[("path", "d1.txt")]),
                    }])
                }
                4 => {
                    step = 5;
                    MockReply::Text(D1_DONE.into())
                }
                _ => failure_reply(FAILURE_PREFIX, "unexpected request after the final text"),
            }
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        let outcome = match ctx.run_session("perform the D1 file workflow") {
            Ok(outcome) => outcome,
            Err(err) => return DimResult::fail(self.id(), err),
        };

        let path = ctx.workdir.join("d1.txt");
        let (_content, edited) = payloads(stress_kib());
        let disk = assert_file_bytes(&path, edited.as_bytes());
        let mut problems = Vec::new();

        if !outcome.success() {
            let mut detail = format!("agent exited with {:?}", outcome.exit_code);
            append_session_output(&mut detail, &outcome);
            problems.push(detail);
        }
        // Abort text wins over the marker: a session that printed both has
        // failed the tool protocol even when the side effect landed.
        if let Err(problem) = check_terminal_marker(&outcome.stdout, D1_DONE, FAILURE_PREFIX) {
            problems.push(problem);
        }
        if let Err(err) = &disk {
            problems.push(err.clone());
        }

        if problems.is_empty() {
            DimResult::pass(
                self.id(),
                format!(
                    "{} contains exactly {}; agent printed `{D1_DONE}`",
                    path.display(),
                    describe_payload(&edited)
                ),
            )
        } else {
            DimResult::fail(self.id(), problems.join("; "))
        }
    }
}

/// The D1 pair (write content, expected final content) under the stress knob:
/// the edit appends a newline to the same padded payload.
fn payloads(kib: usize) -> (String, String) {
    let content = padded_payload(CONTENT, kib);
    let edited = format!("{content}\n");
    (content, edited)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mock::json::Json, protocol::ToolResult};

    fn fake_manifest() -> AgentManifest {
        AgentManifest::parse(
            &Json::parse(include_str!("../../../adapters/fake/adapter.json"))
                .expect("adapter json"),
        )
        .expect("fake manifest")
    }

    fn clean_result(id: &str) -> ToolResult {
        ToolResult {
            id: id.into(),
            content: "ok".into(),
            is_error: false,
        }
    }

    fn request(round: u64, results: Vec<ToolResult>) -> ModelRequest {
        ModelRequest {
            request_index: round,
            tool_results: results,
            ..ModelRequest::default()
        }
    }

    #[test]
    fn script_checks_ids_and_finishes_with_marker() {
        let mut script = D1Fs.script(&fake_manifest());
        let mut replies = Vec::new();
        for round in 0..5u64 {
            let results = if round == 0 {
                Vec::new()
            } else {
                vec![clean_result(&format!("d1-{round}"))]
            };
            replies.push(script(&request(round, results)));
        }

        let ids: Vec<String> = replies[..4]
            .iter()
            .map(|reply| match reply {
                MockReply::Tools(calls) => calls[0].id.clone(),
                other => panic!("expected tool calls, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, ["d1-1", "d1-2", "d1-3", "d1-4"]);
        assert_eq!(replies[4], MockReply::Text(D1_DONE.into()));
    }

    #[test]
    fn script_aborts_on_error_result_and_stays_aborted() {
        let mut script = D1Fs.script(&fake_manifest());
        assert!(matches!(
            script(&request(0, Vec::new())),
            MockReply::Tools(_)
        ));

        let failed = script(&request(
            1,
            vec![ToolResult {
                id: "d1-1".into(),
                content: "write failed".into(),
                is_error: true,
            }],
        ));
        match &failed {
            MockReply::Text(text) => {
                assert!(text.starts_with("d1 script failure:"), "{text}");
                assert!(text.contains("write failed"), "{text}");
                assert!(!text.contains(D1_DONE), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }

        // Once aborted, later (even valid-looking) requests get the failure text.
        let after = script(&request(2, vec![clean_result("d1-2")]));
        assert!(
            matches!(&after, MockReply::Text(text) if text.starts_with("d1 script failure:")),
            "{after:?}"
        );
    }

    #[test]
    fn script_aborts_on_wrong_result_id() {
        let mut script = D1Fs.script(&fake_manifest());
        assert!(matches!(
            script(&request(0, Vec::new())),
            MockReply::Tools(_)
        ));
        let replied = script(&request(1, vec![clean_result("d1-9")]));
        match &replied {
            MockReply::Text(text) => {
                assert!(text.contains("expected tool result id `d1-1`"), "{text}");
                assert!(text.contains("d1-9"), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }

    #[test]
    fn stress_payloads_pad_under_load_and_keep_the_edit_shape() {
        let (plain, plain_edited) = payloads(0);
        assert_eq!(plain, CONTENT);
        assert_eq!(plain_edited, format!("{CONTENT}\n"));

        let (big, big_edited) = payloads(2);
        assert!(big.starts_with(CONTENT));
        assert_eq!(big.len(), CONTENT.len() + 2 * 1024);
        assert_eq!(big_edited, format!("{big}\n"));
    }
}
