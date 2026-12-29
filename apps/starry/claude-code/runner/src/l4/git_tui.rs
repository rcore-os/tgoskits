use std::{fs, path::Path, process::Command, time::Instant};

use super::{
    DimResult, bad_req, check_common_req, find_result, one_line, run_print_session, to_dim_result,
};
use crate::{
    json::Value,
    l3,
    mock::{MockRequest, MockResponse, MockStats, ToolCall},
    workdir::{WorkdirGuard, shell_quote},
};

pub(super) const D4_WRITE_ID: &str = "toolu_l4_d4_write";
pub(super) const D4_GIT_INIT_ID: &str = "toolu_l4_d4_git_init";
pub(super) const D4_READ_ID: &str = "toolu_l4_d4_read";
pub(super) const D4_EDIT_ID: &str = "toolu_l4_d4_edit";
pub(super) const D4_GIT_FINISH_ID: &str = "toolu_l4_d4_git_finish";
pub(super) const D4_DONE: &str = "L4_D4_GIT_DONE";

// ============================================================================
// D4_GIT: Real git init/add/commit -> Edit -> diff/commit/log/status
// ============================================================================

pub(super) fn handle_d4_git(req: &MockRequest, work_dir: &Path, repo_file: &Path) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Write", "Read", "Edit", "Bash"]) {
        return err;
    }
    let work_q = shell_quote(work_dir);
    let file_str = repo_file.to_string_lossy().into_owned();

    if let Some(res) = find_result(&req.tool_results, D4_GIT_FINISH_ID) {
        if res.is_error {
            return bad_req(format!("git finish error: {}", res.content));
        }
        for needle in [
            "-version=1",
            "+version=2",
            "feat: v2",
            "init: v1",
            "CLEAN_OK",
        ] {
            if !res.content.contains(needle) {
                return bad_req(format!(
                    "git finish output missing '{needle}': {:?}",
                    res.content
                ));
            }
        }
        return MockResponse::Text(D4_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D4_EDIT_ID) {
        if res.is_error {
            return bad_req(format!("D4 Edit error: {}", res.content));
        }
        let cmd = format!(
            "cd {work_q} && git diff && git commit -am 'feat: v2' && git log --oneline && test -z \
             \"$(git status --short)\" && echo CLEAN_OK"
        );
        return MockResponse::ToolUse(ToolCall {
            id: D4_GIT_FINISH_ID.to_string(),
            name: "Bash".to_string(),
            input: Value::obj([("command", Value::String(cmd))]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D4_READ_ID) {
        if res.is_error {
            return bad_req(format!("D4 Read error: {}", res.content));
        }
        if !res.content.contains("version=1") {
            return bad_req(format!("D4 Read missing version=1: {:?}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D4_EDIT_ID.to_string(),
            name: "Edit".to_string(),
            input: Value::obj([
                ("file_path", Value::String(file_str)),
                ("old_string", Value::String("version=1".to_string())),
                ("new_string", Value::String("version=2".to_string())),
            ]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D4_GIT_INIT_ID) {
        if res.is_error {
            return bad_req(format!("git init/commit error: {}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D4_READ_ID.to_string(),
            name: "Read".to_string(),
            input: Value::obj([("file_path", Value::String(file_str))]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D4_WRITE_ID) {
        if res.is_error {
            return bad_req(format!("D4 Write error: {}", res.content));
        }
        let cmd = format!(
            "cd {work_q} && git init && git config user.name StarryTester && git config \
             user.email tester@starry.local && git add repo.txt && git commit -m 'init: v1'"
        );
        return MockResponse::ToolUse(ToolCall {
            id: D4_GIT_INIT_ID.to_string(),
            name: "Bash".to_string(),
            input: Value::obj([("command", Value::String(cmd))]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D4 tool_results: {:?}",
            req.tool_results
        ));
    }

    MockResponse::ToolUse(ToolCall {
        id: D4_WRITE_ID.to_string(),
        name: "Write".to_string(),
        input: Value::obj([
            ("file_path", Value::String(file_str)),
            ("content", Value::String("version=1\n".to_string())),
        ]),
    })
}

pub(super) fn run_d4_git(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d4_git")), "claude-l4-d4")?;
        let work = guard.work_dir();
        let repo_file = work.join("repo.txt");
        let (work_cb, file_cb) = (work.clone(), repo_file.clone());
        let prompt = format!(
            "Initialize a git repository in {}, commit repo.txt v1, edit it to v2, inspect diff, \
             and commit v2.",
            work.display()
        );
        let stats = run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D4_DONE,
            (6, 6, 6, 5, 5, 0),
            move |req| handle_d4_git(req, &work_cb, &file_cb),
        )?;

        // Independent host-side verification of git repo state and edited file contents.
        let repo_content = fs::read_to_string(&repo_file)
            .map_err(|e| format!("read {}: {e}", repo_file.display()))?;
        if repo_content != "version=2\n" {
            return Err(format!("repo.txt mismatch: {repo_content:?}"));
        }
        let cnt_out = Command::new("git")
            .args(["-C", &work.to_string_lossy(), "rev-list", "--count", "HEAD"])
            .output()
            .map_err(|e| format!("git rev-list: {e}"))?;
        if !cnt_out.status.success() {
            return Err(format!("git rev-list failed: {}", cnt_out.status));
        }
        let cnt = String::from_utf8_lossy(&cnt_out.stdout).trim().to_string();
        if cnt != "2" {
            return Err(format!("expected 2 git commits, found {cnt:?}"));
        }
        let st_out = Command::new("git")
            .args(["-C", &work.to_string_lossy(), "status", "--short"])
            .output()
            .map_err(|e| format!("git status: {e}"))?;
        if !st_out.status.success() || !st_out.stdout.is_empty() {
            return Err(format!(
                "git worktree not clean: {:?}",
                String::from_utf8_lossy(&st_out.stdout)
            ));
        }
        Ok(stats)
    })();
    to_dim_result(
        "D4_GIT",
        "git_workflow",
        t0.elapsed(),
        res,
        "init+commit+edit+diff+2 commits+clean verified",
    )
}

// ============================================================================
// D6_TUI: Real PTY TUI Display & Multi-Turn Interaction (reuses Level 3)
// ============================================================================

pub(super) fn run_d6_tui(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let elapsed;
    match l3::run_l3_checked(Some(parent.join("d6_tui")), claude_bin) {
        Ok(out) => {
            elapsed = t0.elapsed();
            DimResult {
                id: "D6_TUI",
                name: "pty_tui_multiturn",
                passed: true,
                elapsed_ms: elapsed.as_millis(),
                requests: out.total_requests,
                tool_calls: 0,
                tool_results: 0,
                tool_errors: 0,
                detail: format!(
                    "PTY TIOCSWINSZ 120->100 + 2-turn history + Ctrl-C + /exit (queries={})",
                    out.pty_queries
                ),
            }
        }
        Err(err) => {
            elapsed = t0.elapsed();
            DimResult {
                id: "D6_TUI",
                name: "pty_tui_multiturn",
                passed: false,
                elapsed_ms: elapsed.as_millis(),
                requests: 0,
                tool_calls: 0,
                tool_results: 0,
                tool_errors: 0,
                detail: one_line(&err),
            }
        }
    }
}
