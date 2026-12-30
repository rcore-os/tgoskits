//! D3_SEARCH: find a unique symbol in a sample tree and exclude decoys.
//!
//! The fake agent has no native search tool, so this dimension drives the
//! harness's shell tool (`grep -rn`) and declares `shell` as its capability;
//! native search/fetch/git tool selection is a later extension. The script
//! checks the tool result id/flag and the hit set; `run` additionally re-runs
//! the same search itself after the session, so the evidence never depends on
//! what the agent claimed.

use std::{fs, path::Path};

use crate::{
    adapter::manifest::AgentManifest,
    core::{
        assert::run_shell,
        dimension::{DimCtx, DimResult, Dimension},
    },
    dimensions::{
        append_session_output, check_terminal_marker, check_tool_result, failure_reply, json_input,
    },
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// The single symbol that must be found.
const SYMBOL: &str = "harness_unique_symbol_9f3c";
/// File contents written before the session starts. `src/noise.rs` holds a
/// similar but different symbol, and `tests/other.rs` mentions that decoy in a
/// comment; an exact search must match neither.
const LIB_RS: &str = "pub fn harness_unique_symbol_9f3c() {}\n";
const NOISE_RS: &str = "pub fn harness_unique_symbol_9f3b() {}\n";
const OTHER_RS: &str = "// harness_unique_symbol_9f3b is only referenced here\n";
/// The search command both the harness and `run` execute.
const GREP_COMMAND: &str = "grep -rn \"harness_unique_symbol_9f3c\" .";
/// Distinctive terminal reply the harness must print for a `PASS`.
const D3_DONE: &str = "d3 done";
/// Prefix of every abort reply.
const FAILURE_PREFIX: &str = "d3 script failure";
/// Number of tool rounds before the terminal text.
const TOOL_ROUNDS: usize = 1;

pub struct D3Search;

impl Dimension for D3Search {
    fn id(&self) -> &'static str {
        "D3_SEARCH"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        // Native search tools do not exist in v1; every harness must expose a
        // shell so the dimension can run `grep` (native tools: later extension).
        &["shell"]
    }

    fn script(
        &self,
        _manifest: &AgentManifest,
    ) -> Box<dyn FnMut(&ModelRequest) -> MockReply + Send> {
        let mut step = 0usize;
        let mut failure: Option<String> = None;

        Box::new(move |request: &ModelRequest| {
            if let Some(reason) = &failure {
                return failure_reply(FAILURE_PREFIX, reason);
            }

            // The result checked here is the only content any later step may
            // verify: a second lookup could pick a different listing of the
            // same id than the one this function accepted.
            let mut checked = None;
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
                let expected = format!("d3-{step}");
                match check_tool_result(request, &expected) {
                    Ok(result) => checked = Some(result),
                    Err(reason) => {
                        failure = Some(reason.clone());
                        return failure_reply(FAILURE_PREFIX, &reason);
                    }
                }
            }

            match step {
                0 => {
                    step = 1;
                    MockReply::Tools(vec![ToolCall {
                        id: "d3-1".into(),
                        name: "shell".into(),
                        input_json: json_input(&[("command", GREP_COMMAND)]),
                    }])
                }
                1 => {
                    // The clean result was checked above; now prove the hit set
                    // is exactly the live symbol, never a decoy.
                    let content = checked
                        .map(|result| result.content.as_str())
                        .unwrap_or_default();
                    if let Err(reason) = verify_search_output(content) {
                        failure = Some(reason.clone());
                        return failure_reply(FAILURE_PREFIX, &reason);
                    }
                    step = 2;
                    MockReply::Text(D3_DONE.into())
                }
                _ => failure_reply(FAILURE_PREFIX, "unexpected request after the final text"),
            }
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        if let Err(err) = create_sample_tree(ctx.workdir) {
            return DimResult::fail(self.id(), err);
        }

        let session = ctx.run_session("perform the D3 search workflow");
        let hit = assert_unique_hit(ctx.workdir);

        let mut problems = Vec::new();
        let mut hit_line = None;

        match &session {
            Err(err) => problems.push(err.clone()),
            Ok(outcome) => {
                if !outcome.success() {
                    let mut detail = format!("agent exited with {:?}", outcome.exit_code);
                    append_session_output(&mut detail, outcome);
                    problems.push(detail);
                }
                if let Err(err) = check_terminal_marker(&outcome.stdout, D3_DONE, FAILURE_PREFIX) {
                    problems.push(err);
                }
            }
        }

        match &hit {
            Err(err) => problems.push(err.clone()),
            Ok(line) => hit_line = Some(line.clone()),
        }

        if problems.is_empty() {
            DimResult::pass(
                self.id(),
                format!(
                    "search matched exactly `{}`; agent printed `{D3_DONE}`",
                    hit_line.unwrap_or_default()
                ),
            )
        } else {
            DimResult::fail(self.id(), problems.join("; "))
        }
    }
}

/// Materialise the sample tree: one exact hit, two near-miss decoys.
fn create_sample_tree(workdir: &Path) -> Result<(), String> {
    for (relative, contents) in [
        ("src/lib.rs", LIB_RS),
        ("src/noise.rs", NOISE_RS),
        ("tests/other.rs", OTHER_RS),
    ] {
        let path = workdir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("create {}: {err}", parent.display()))?;
        }
        fs::write(&path, contents).map_err(|err| format!("write {}: {err}", path.display()))?;
    }
    Ok(())
}

/// Re-run the exact search and require one matching line, in `src/lib.rs`.
fn assert_unique_hit(workdir: &Path) -> Result<String, String> {
    let output = run_shell(workdir, GREP_COMMAND)?;
    if !output.status.success() {
        return Err(format!(
            "`{GREP_COMMAND}` exited with {} (stdout: {:?}, stderr: {:?})",
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.len() != 1 {
        return Err(format!(
            "expected exactly one matching file line, got {}: {:?}",
            lines.len(),
            stdout.trim()
        ));
    }

    let line = lines[0];
    if !line.contains("src/lib.rs") {
        return Err(format!("expected the hit in src/lib.rs, got `{line}`"));
    }
    if line.contains("src/noise.rs") || line.contains("tests/other.rs") {
        return Err(format!("search hit a decoy file: `{line}`"));
    }
    Ok(line.to_string())
}

/// Script-side check of the harness's search output.
fn verify_search_output(content: &str) -> Result<(), String> {
    if content.contains("src/noise.rs") || content.contains("tests/other.rs") {
        return Err(format!(
            "search output includes a decoy file; expected only src/lib.rs, got {:?}",
            content.trim()
        ));
    }
    if !content.contains("src/lib.rs") {
        return Err(format!(
            "search output does not include src/lib.rs: {:?}",
            content.trim()
        ));
    }
    if !content.contains(SYMBOL) {
        return Err(format!(
            "search output does not contain `{SYMBOL}`: {:?}",
            content.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;
    use crate::{mock::json::Json, protocol::ToolResult};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-suite-d3-{name}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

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

    fn clean_result(id: &str, content: &str) -> ToolResult {
        ToolResult {
            id: id.into(),
            content: content.into(),
            is_error: false,
        }
    }

    fn hit_line() -> String {
        format!("./src/lib.rs:1:{LIB_RS}")
    }

    #[test]
    fn sample_tree_has_exactly_one_exact_hit() {
        let dir = temp_dir("tree");
        create_sample_tree(&dir).expect("create sample tree");

        let line = assert_unique_hit(&dir).expect("one exact hit");
        assert!(line.contains("src/lib.rs"), "{line}");
        assert!(!line.contains("noise"), "{line}");
        assert!(!line.contains("other"), "{line}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_checks_result_and_finishes_with_marker() {
        let mut script = D3Search.script(&fake_manifest());

        let first = script(&request(0, Vec::new()));
        match &first {
            MockReply::Tools(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "d3-1");
                // Scripts emit abstract tool keys; the adapter layer renames
                // them to the harness's concrete tools on the wire.
                assert_eq!(calls[0].name, "shell");
                assert!(
                    calls[0].input_json.contains("grep -rn"),
                    "{}",
                    calls[0].input_json
                );
                assert!(
                    calls[0].input_json.contains(SYMBOL),
                    "{}",
                    calls[0].input_json
                );
            }
            other => panic!("expected a tool call, got {other:?}"),
        }

        let second = script(&request(1, vec![clean_result("d3-1", &hit_line())]));
        assert_eq!(second, MockReply::Text(D3_DONE.into()));

        let after = script(&request(2, vec![clean_result("d3-2", "x")]));
        assert!(
            matches!(&after, MockReply::Text(text) if text.starts_with(FAILURE_PREFIX)),
            "{after:?}"
        );
    }

    #[test]
    fn script_aborts_when_output_includes_a_decoy() {
        let mut script = D3Search.script(&fake_manifest());
        assert!(matches!(
            script(&request(0, Vec::new())),
            MockReply::Tools(_)
        ));

        let decoy = format!("./src/lib.rs:1:{LIB_RS}./src/noise.rs:1:{NOISE_RS}");
        let replied = script(&request(1, vec![clean_result("d3-1", &decoy)]));
        match &replied {
            MockReply::Text(text) => {
                assert!(text.starts_with(FAILURE_PREFIX), "{text}");
                assert!(text.contains("noise.rs"), "{text}");
                assert!(!text.contains(D3_DONE), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }

    #[test]
    fn script_aborts_on_error_result_and_wrong_id() {
        let mut script = D3Search.script(&fake_manifest());
        script(&request(0, Vec::new()));
        let failed = script(&request(
            1,
            vec![ToolResult {
                id: "d3-1".into(),
                content: "grep: no such file".into(),
                is_error: true,
            }],
        ));
        match &failed {
            MockReply::Text(text) => {
                assert!(text.starts_with(FAILURE_PREFIX), "{text}");
                assert!(text.contains("reported an error"), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }

        let mut script = D3Search.script(&fake_manifest());
        script(&request(0, Vec::new()));
        let wrong = script(&request(1, vec![clean_result("d3-9", &hit_line())]));
        match &wrong {
            MockReply::Text(text) => {
                assert!(text.contains("expected tool result id `d3-1`"), "{text}");
                assert!(text.contains("d3-9"), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }
}
