//! D4_GIT: commit, edit, commit again, and leave a clean tree.
//!
//! The fake agent has no native git tool, so this dimension drives the real
//! `git` CLI through the shell tool; native git/search/fetch tools are a later
//! extension. The script verifies every tool result by id and error flag, and
//! `run` independently inspects the repository with `run_shell`, so PASS
//! depends on the real history, not on what the harness reported.

use std::path::Path;

use crate::{
    adapter::manifest::AgentManifest,
    core::{
        assert::{assert_file_bytes, run_shell},
        dimension::{DimCtx, DimResult, Dimension},
    },
    dimensions::{
        append_session_output, check_terminal_marker, check_tool_result, failure_reply, json_input,
        tool_name,
    },
    protocol::{MockReply, ModelRequest, ToolCall},
};

/// First commit content.
const NOTES_ONE: &str = "one\n";
/// Final content after the second commit.
const NOTES_TWO: &str = "one\ntwo\n";
/// Distinctive terminal reply the harness must print for a `PASS`.
const D4_DONE: &str = "d4 done";
/// Prefix of every abort reply.
const FAILURE_PREFIX: &str = "d4 script failure";
/// Number of tool rounds before the terminal text.
const TOOL_ROUNDS: usize = 4;

/// Initialise a repository, configure an identity, and commit `notes.txt`.
const INIT_AND_FIRST_COMMIT: &str = "git init -q && git config user.email harness@example.com && \
                                     git config user.name Harness && git add notes.txt && git \
                                     commit -qm first";
/// Append the second line and commit it.
const SECOND_COMMIT: &str =
    "printf 'two\\n' >> notes.txt && git add notes.txt && git commit -qm second";
/// Read back both history and worktree state.
const HISTORY_AND_STATUS: &str = "git rev-list --count HEAD && git status --porcelain";

pub struct D4Git;

impl Dimension for D4Git {
    fn id(&self) -> &'static str {
        "D4_GIT"
    }

    fn required_tools(&self) -> &'static [&'static str] {
        // Round 0 writes notes.txt through the harness's write tool; the
        // remaining rounds drive the real git CLI through the shell. Both keys
        // are part of the capability contract so a manifest without `write`
        // skips D4 instead of failing it. Native git tools are a later
        // extension.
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
                let expected = format!("d4-{step}");
                if let Err(reason) = check_tool_result(request, &expected) {
                    failure = Some(reason.clone());
                    return failure_reply(FAILURE_PREFIX, &reason);
                }
            }

            match step {
                0 => {
                    step = 1;
                    MockReply::Tools(vec![ToolCall {
                        id: "d4-1".into(),
                        name: write.clone(),
                        input_json: json_input(&[("path", "notes.txt"), ("content", NOTES_ONE)]),
                    }])
                }
                1 => {
                    step = 2;
                    MockReply::Tools(vec![ToolCall {
                        id: "d4-2".into(),
                        name: shell.clone(),
                        input_json: json_input(&[("command", INIT_AND_FIRST_COMMIT)]),
                    }])
                }
                2 => {
                    step = 3;
                    MockReply::Tools(vec![ToolCall {
                        id: "d4-3".into(),
                        name: shell.clone(),
                        input_json: json_input(&[("command", SECOND_COMMIT)]),
                    }])
                }
                3 => {
                    step = 4;
                    MockReply::Tools(vec![ToolCall {
                        id: "d4-4".into(),
                        name: shell.clone(),
                        input_json: json_input(&[("command", HISTORY_AND_STATUS)]),
                    }])
                }
                4 => {
                    step = 5;
                    MockReply::Text(D4_DONE.into())
                }
                _ => failure_reply(FAILURE_PREFIX, "unexpected request after the final text"),
            }
        })
    }

    fn run(&self, ctx: &mut DimCtx<'_>) -> DimResult {
        let session = ctx.run_session("perform the D4 git workflow");
        let repository = assert_repository(ctx.workdir);
        let notes = assert_file_bytes(&ctx.workdir.join("notes.txt"), NOTES_TWO.as_bytes());

        let mut problems = Vec::new();
        let mut commits = None;

        match &session {
            Err(err) => problems.push(err.clone()),
            Ok(outcome) => {
                if !outcome.success() {
                    let mut detail = format!("agent exited with {:?}", outcome.exit_code);
                    append_session_output(&mut detail, outcome);
                    problems.push(detail);
                }
                if let Err(err) = check_terminal_marker(&outcome.stdout, D4_DONE, FAILURE_PREFIX) {
                    problems.push(err);
                }
            }
        }

        match &repository {
            Err(err) => problems.push(err.clone()),
            Ok(count) => commits = Some(count.clone()),
        }
        if let Err(err) = &notes {
            problems.push(err.clone());
        }

        if problems.is_empty() {
            DimResult::pass(
                self.id(),
                format!(
                    "git history has {} commits, the working tree is clean and notes.txt is {:?}; \
                     agent printed `{D4_DONE}`",
                    commits.unwrap_or_default(),
                    NOTES_TWO
                ),
            )
        } else {
            DimResult::fail(self.id(), problems.join("; "))
        }
    }
}

/// Independently assert: exactly two commits and a clean working tree.
fn assert_repository(workdir: &Path) -> Result<String, String> {
    let count = run_shell(workdir, "git rev-list --count HEAD")?;
    if !count.status.success() {
        return Err(format!(
            "`git rev-list --count HEAD` exited with {}; stderr: {}",
            count.status,
            String::from_utf8_lossy(&count.stderr).trim()
        ));
    }
    let count = String::from_utf8_lossy(&count.stdout).trim().to_string();
    if count != "2" {
        return Err(format!("expected 2 commits, got {count}"));
    }

    let status = run_shell(workdir, "git status --porcelain")?;
    if !status.status.success() {
        return Err(format!(
            "`git status --porcelain` exited with {}; stderr: {}",
            status.status,
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    let porcelain = String::from_utf8_lossy(&status.stdout);
    if !porcelain.trim().is_empty() {
        return Err(format!(
            "working tree is dirty: {}",
            porcelain.trim().replace('\n', " | ")
        ));
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;
    use crate::{mock::json::Json, protocol::ToolResult};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-suite-d4-{name}-{}-{}",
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

    fn clean_result(id: &str) -> ToolResult {
        ToolResult {
            id: id.into(),
            content: "ok".into(),
            is_error: false,
        }
    }

    #[test]
    fn required_tools_cover_both_write_and_shell() {
        let tools = D4Git.required_tools();
        assert!(tools.contains(&"write"), "{tools:?}");
        assert!(tools.contains(&"shell"), "{tools:?}");
    }

    #[test]
    fn script_checks_ids_and_finishes_with_marker() {
        let mut script = D4Git.script(&fake_manifest());
        let mut replies = Vec::new();
        for round in 0..6u64 {
            let results = if round == 0 {
                Vec::new()
            } else {
                vec![clean_result(&format!("d4-{round}"))]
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
        assert_eq!(ids, ["d4-1", "d4-2", "d4-3", "d4-4"]);
        assert_eq!(replies[4], MockReply::Text(D4_DONE.into()));
        assert!(
            matches!(&replies[5], MockReply::Text(text) if text.starts_with(FAILURE_PREFIX)),
            "{:?}",
            replies[5]
        );
    }

    #[test]
    fn script_aborts_when_a_git_step_fails() {
        let mut script = D4Git.script(&fake_manifest());
        assert!(matches!(
            script(&request(0, Vec::new())),
            MockReply::Tools(_)
        ));
        assert!(matches!(
            script(&request(1, vec![clean_result("d4-1")])),
            MockReply::Tools(_)
        ));

        let failed = script(&request(
            2,
            vec![ToolResult {
                id: "d4-2".into(),
                content: "git: not found".into(),
                is_error: true,
            }],
        ));
        match &failed {
            MockReply::Text(text) => {
                assert!(text.starts_with(FAILURE_PREFIX), "{text}");
                assert!(text.contains("d4-2"), "{text}");
                assert!(text.contains("git: not found"), "{text}");
                assert!(!text.contains(D4_DONE), "{text}");
            }
            other => panic!("expected failure text, got {other:?}"),
        }
    }

    #[test]
    fn two_commits_and_clean_tree_are_accepted_dirty_tree_is_rejected() {
        let dir = temp_dir("repo");
        let setup = run_shell(
            &dir,
            &format!("printf 'one\\n' > notes.txt && {INIT_AND_FIRST_COMMIT} && {SECOND_COMMIT}"),
        )
        .expect("spawn git setup");
        assert!(
            setup.status.success(),
            "git setup failed: {}",
            String::from_utf8_lossy(&setup.stderr)
        );

        let count = assert_repository(&dir).expect("clean two-commit repository");
        assert_eq!(count, "2");
        assert_eq!(
            fs::read(dir.join("notes.txt")).expect("notes.txt"),
            NOTES_TWO.as_bytes()
        );

        let dirty = run_shell(&dir, "printf 'three\\n' >> notes.txt").expect("append");
        assert!(dirty.status.success());
        let err = assert_repository(&dir).expect_err("dirty tree must be rejected");
        assert!(err.contains("dirty"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
