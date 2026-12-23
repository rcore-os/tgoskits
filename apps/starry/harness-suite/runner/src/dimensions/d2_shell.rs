//! D2_SHELL: write C source, compile it under `-Wall -Wextra -Werror`, run it.
//!
//! The mock verifies the write and shell tool results by id and error flag; a
//! skipped or failed tool aborts the script so the success marker is never
//! printed. The harness compiles and runs the program through its shell tool,
//! and the dimension then runs the produced binary independently and compares
//! stdout. The artifact is the evidence, not the tool result text.

use crate::{
    adapter::manifest::AgentManifest,
    core::{
        assert::run_shell,
        dimension::{DimCtx, DimResult, Dimension},
    },
    dimensions::{
        append_session_output, check_terminal_marker, check_tool_result, failure_reply, json_input,
        tool_name,
    },
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// Program source. The raw string keeps the C `\n` escape intact.
const HELLO_C: &str = r#"#include <stdio.h>
int main(void){printf("HELLO\n");return 0;}
"#;

/// Expected stdout of the compiled artifact.
const HELLO_OUT: &str = "HELLO\n";
/// Distinctive terminal reply the harness must print for a `PASS`.
const D2_DONE: &str = "d2 done";
/// Prefix of every abort reply.
const FAILURE_PREFIX: &str = "d2 script failure";
/// Number of tool rounds before the terminal text.
const TOOL_ROUNDS: usize = 2;

pub struct D2Shell;

impl Dimension for D2Shell {
    fn id(&self) -> &'static str {
        "D2_SHELL"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        &["write", "shell"]
    }

    fn script(
        &self,
        manifest: &AgentManifest,
    ) -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send> {
        let write = tool_name(manifest, "write");
        let shell = tool_name(manifest, "shell");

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
                let expected = format!("d2-{step}");
                if let Err(reason) = check_tool_result(request, &expected) {
                    failure = Some(reason.clone());
                    return failure_reply(FAILURE_PREFIX, &reason);
                }
            }

            match step {
                0 => {
                    step = 1;
                    MockReply::Tools(vec![ToolCall {
                        id: "d2-1".into(),
                        name: write.clone(),
                        input_json: json_input(&[("path", "hello.c"), ("content", HELLO_C)]),
                    }])
                }
                1 => {
                    step = 2;
                    MockReply::Tools(vec![ToolCall {
                        id: "d2-2".into(),
                        name: shell.clone(),
                        input_json: json_input(&[(
                            "command",
                            "gcc -Wall -Wextra -Werror -o hello hello.c && ./hello",
                        )]),
                    }])
                }
                2 => {
                    step = 3;
                    MockReply::Text(D2_DONE.into())
                }
                _ => failure_reply(FAILURE_PREFIX, "unexpected request after the final text"),
            }
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        let session = ctx.run_session("perform the D2 build workflow");
        let artifact = run_shell(ctx.workdir, "./hello");

        let mut problems = Vec::new();
        let mut artifact_stdout = None;

        match &session {
            Err(err) => problems.push(err.clone()),
            Ok(outcome) => {
                if !outcome.success() {
                    let mut detail = format!("agent exited with {:?}", outcome.exit_code);
                    append_session_output(&mut detail, outcome);
                    problems.push(detail);
                }
                // Abort text wins over the marker: a session that printed
                // both has failed the tool protocol even when the build and
                // artifact checks pass.
                if let Err(problem) =
                    check_terminal_marker(&outcome.stdout, D2_DONE, FAILURE_PREFIX)
                {
                    problems.push(problem);
                }
            }
        }

        match &artifact {
            Err(err) => problems.push(err.clone()),
            Ok(output) => {
                if !output.status.success() {
                    problems.push(format!("`./hello` exited with {}", output.status));
                }
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                if stdout == HELLO_OUT {
                    artifact_stdout = Some(stdout);
                } else {
                    problems.push(format!(
                        "`./hello` printed {:?}, expected {:?}",
                        stdout, HELLO_OUT
                    ));
                }
            }
        }

        if problems.is_empty() {
            DimResult::pass(
                self.id(),
                format!(
                    "hello.c compiled under -Wall -Wextra -Werror; ./hello printed {:?}; agent \
                     printed `{D2_DONE}`",
                    artifact_stdout.unwrap_or_default()
                ),
            )
        } else {
            DimResult::fail(self.id(), problems.join("; "))
        }
    }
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

    fn request(round: u64, results: Vec<ToolResult>) -> ModelRequest {
        ModelRequest {
            request_index: round,
            tool_results: results,
            ..ModelRequest::default()
        }
    }

    fn clean_result(id: &str) -> ToolResult {
        ToolResult {
            id: id.into(),
            content: "ok".into(),
            is_error: false,
        }
    }

    #[test]
    fn script_checks_ids_and_finishes_with_marker() {
        let mut script = D2Shell.script(&fake_manifest());
        let mut replies = Vec::new();
        for round in 0..3u64 {
            let results = if round == 0 {
                Vec::new()
            } else {
                vec![clean_result(&format!("d2-{round}"))]
            };
            replies.push(script(&request(round, results)));
        }

        let ids: Vec<String> = replies[..2]
            .iter()
            .map(|reply| match reply {
                MockReply::Tools(calls) => calls[0].id.clone(),
                other => panic!("expected tool calls, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, ["d2-1", "d2-2"]);
        assert_eq!(replies[2], MockReply::Text(D2_DONE.into()));
    }

    #[test]
    fn script_aborts_when_the_compile_tool_fails() {
        let mut script = D2Shell.script(&fake_manifest());
        assert!(matches!(
            script(&request(0, Vec::new())),
            MockReply::Tools(_)
        ));
        assert!(matches!(
            script(&request(1, vec![clean_result("d2-1")])),
            MockReply::Tools(_)
        ));

        let failed = script(&request(
            2,
            vec![ToolResult {
                id: "d2-2".into(),
                content: "gcc: error: hello.c".into(),
                is_error: true,
            }],
        ));
        match &failed {
            MockReply::Text(text) => {
                assert!(text.starts_with("d2 script failure:"), "{text}");
                assert!(text.contains("d2-2"), "{text}");
                assert!(text.contains("gcc: error"), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }
}
