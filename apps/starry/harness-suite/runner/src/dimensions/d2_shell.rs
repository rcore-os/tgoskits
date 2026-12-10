//! D2_SHELL: write C source, compile it under `-Wall -Wextra -Werror`, run it.
//!
//! The harness compiles and runs the program through its shell tool; the
//! dimension then runs the produced binary independently and compares stdout.
//! The artifact is the evidence, not the tool result text.

use crate::{
    adapter::manifest::AgentManifest,
    core::{
        assert::run_shell,
        dimension::{DimCtx, DimResult, Dimension},
    },
    dimensions::{append_session_output, json_input, tool_name},
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// Program source. The raw string keeps the C `\n` escape intact.
const HELLO_C: &str = r#"#include <stdio.h>
int main(void){printf("HELLO\n");return 0;}
"#;

/// Expected stdout of the compiled artifact.
const HELLO_OUT: &str = "HELLO\n";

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
        Box::new(move |request: &ModelRequest| match request.request_index {
            0 => MockReply::Tools(vec![ToolCall {
                id: "d2-1".into(),
                name: write.clone(),
                input_json: json_input(&[("path", "hello.c"), ("content", HELLO_C)]),
            }]),
            1 => MockReply::Tools(vec![ToolCall {
                id: "d2-2".into(),
                name: shell.clone(),
                input_json: json_input(&[(
                    "command",
                    "gcc -Wall -Wextra -Werror -o hello hello.c && ./hello",
                )]),
            }]),
            _ => MockReply::Text("d2 done".into()),
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        let session = ctx.run_session("perform the D2 build workflow");
        let artifact = run_shell(ctx.workdir, "./hello");

        let mut problems = Vec::new();
        let mut artifact_stdout = None;

        match &session {
            Err(err) => problems.push(err.clone()),
            Ok(outcome) if !outcome.success() => {
                let mut detail = format!("agent exited with {:?}", outcome.exit_code);
                append_session_output(&mut detail, outcome);
                problems.push(detail);
            }
            Ok(_) => {}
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
                    "hello.c compiled under -Wall -Wextra -Werror; ./hello printed {:?}",
                    artifact_stdout.unwrap_or_default()
                ),
            )
        } else {
            DimResult::fail(self.id(), problems.join("; "))
        }
    }
}
