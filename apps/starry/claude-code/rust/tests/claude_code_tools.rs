//! Tool behavior: file read/write, shell execution, and git operations.
//!
//! These scenarios run unchanged on Linux hosts and inside StarryOS guests.

use std::{
    cell::Cell,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use claude_code::{
    api::AgentEvent,
    tools::{ShellOutput, ToolSet, read_file, run_shell, write_file},
};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("claude-code-tools-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn file_write_then_read_roundtrip() {
    let dir = temp_dir("roundtrip");
    let path = dir.join("note.txt");

    write_file(&path, "hello starry").expect("write should succeed");
    let content = read_file(&path).expect("read should succeed");
    assert_eq!(content, "hello starry");
}

#[test]
fn read_missing_file_reports_error() {
    let dir = temp_dir("missing");
    let err = read_file(&dir.join("absent.txt")).expect_err("missing file must fail");
    assert!(
        format!("{err:#}").contains("absent.txt"),
        "error should name the missing file: {err:#}"
    );
}

#[test]
fn write_file_creates_parent_directories() {
    let dir = temp_dir("parents");
    let path = dir.join("a/b/c.txt");

    write_file(&path, "nested").expect("nested write should succeed");
    assert_eq!(fs::read_to_string(&path).unwrap(), "nested");
}

#[test]
fn shell_captures_stdout_stderr_and_exit_code() {
    let dir = temp_dir("shell");
    let out =
        run_shell("echo to-stdout; echo to-stderr >&2; exit 7", &dir).expect("shell should run");

    assert_eq!(out.exit_code, 7);
    assert!(out.stdout.contains("to-stdout"), "stdout: {:?}", out.stdout);
    assert!(out.stderr.contains("to-stderr"), "stderr: {:?}", out.stderr);
}

#[test]
fn shell_success_has_zero_exit_code() {
    let dir = temp_dir("shell-ok");
    let out = run_shell("echo ok", &dir).expect("shell should run");
    assert_eq!(out.exit_code, 0);
    assert!(out.stdout.contains("ok"));
    assert!(out.stderr.is_empty());
}

#[test]
fn shell_missing_command_reports_nonzero_exit() {
    let dir = temp_dir("shell-missing");
    // `sh -c` reports a missing command through the exit code, not a panic.
    let out = run_shell("definitely-not-a-real-command-42", &dir).expect("shell should run");
    assert_ne!(out.exit_code, 0);
}

#[test]
fn toolset_dispatches_write_read_and_shell() {
    let dir = temp_dir("dispatch");
    let tools = ToolSet::new(&dir);

    let written = tools
        .execute(
            "write_file",
            &serde_json::json!({"path": "x.txt", "content": "payload"}),
        )
        .expect("write_file tool");
    assert!(written.contains("x.txt"), "write result: {written}");

    let read = tools
        .execute("read_file", &serde_json::json!({"path": "x.txt"}))
        .expect("read_file tool");
    assert_eq!(read, "payload");

    let shell = tools
        .execute(
            "run_shell",
            &serde_json::json!({"command": "echo dispatched"}),
        )
        .expect("run_shell tool");
    assert!(shell.contains("dispatched"), "shell result: {shell}");
    assert!(shell.contains("exit_code: 0"), "shell result: {shell}");
}

#[test]
fn toolset_unknown_tool_is_error() {
    let dir = temp_dir("unknown");
    let tools = ToolSet::new(&dir);
    let err = tools
        .execute("frobnicate", &serde_json::json!({}))
        .expect_err("unknown tool must fail");
    assert!(format!("{err:#}").contains("frobnicate"));
}

#[test]
fn toolset_read_error_is_error_result() {
    let dir = temp_dir("read-err");
    let tools = ToolSet::new(&dir);
    let err = tools
        .execute("read_file", &serde_json::json!({"path": "nope.txt"}))
        .expect_err("missing file must fail");
    assert!(format!("{err:#}").contains("nope.txt"));
}

#[test]
fn write_file_missing_content_errors_without_truncating() {
    let dir = temp_dir("write-missing-content");
    let tools = ToolSet::new(&dir);
    tools
        .execute(
            "write_file",
            &serde_json::json!({"path": "important.txt", "content": "precious"}),
        )
        .expect("initial write");

    let missing = tools
        .execute("write_file", &serde_json::json!({"path": "important.txt"}))
        .expect_err("missing content must be rejected");
    assert!(
        format!("{missing:#}").contains("content"),
        "error should name the missing argument: {missing:#}"
    );
    assert_eq!(
        read_file(&dir.join("important.txt")).expect("file still readable"),
        "precious",
        "a rejected write must leave the original content untouched"
    );

    let wrong_type = tools
        .execute(
            "write_file",
            &serde_json::json!({"path": "important.txt", "content": 123}),
        )
        .expect_err("non-string content must be rejected");
    assert!(format!("{wrong_type:#}").contains("content"));
    assert_eq!(read_file(&dir.join("important.txt")).unwrap(), "precious");

    tools
        .execute(
            "write_file",
            &serde_json::json!({"path": "important.txt", "content": ""}),
        )
        .expect("explicit empty content is an intentional truncate");
    assert_eq!(read_file(&dir.join("important.txt")).unwrap(), "");
}

#[test]
fn tracked_shell_background_job_keeps_ticks_and_interrupt_until_drain_ends() {
    let dir = temp_dir("shell-background");
    let tools = ToolSet::new(&dir);
    let ticks = Cell::new(0u32);
    let interrupted_in_drain = Cell::new(false);
    let started = Instant::now();

    let out = tools
        .execute_with_tick(
            "run_shell",
            &serde_json::json!({"command": "sleep 5 &"}),
            Some(&mut |event| {
                if matches!(event, AgentEvent::Tick) {
                    let seen = ticks.get() + 1;
                    ticks.set(seen);
                    if seen == 10 {
                        // The direct shell exits within the first couple of
                        // ticks; the tenth tick can only arrive while output
                        // pipes are still draining, which is when the
                        // job-group handle must remain live.
                        interrupted_in_drain.set(tools.interrupt_active());
                    }
                }
            }),
        )
        .expect("tracked shell must return");

    assert!(
        interrupted_in_drain.get(),
        "interrupt_active() must still reach the job group while output pipes drain"
    );
    assert!(
        ticks.get() >= 10,
        "ticks must keep pumping during drain (saw {})",
        ticks.get()
    );
    assert!(
        out.contains("exit_code: 0"),
        "the direct shell exits normally before the interrupt: {out}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the background sleep must die from the group SIGINT so drain ends early (took {:?})",
        started.elapsed()
    );
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    claude_code::tools::git::run(dir, args).expect("git command should succeed")
}

#[test]
fn git_init_add_commit_status_log_and_diff() {
    let dir = temp_dir("git");
    git_ok(&dir, &["init", "-q"]);
    // Keep commits deterministic without touching the host/global config.
    git_ok(&dir, &["config", "user.name", "Claude Code Test"]);
    git_ok(
        &dir,
        &["config", "user.email", "claude-code@example.invalid"],
    );

    write_file(&dir.join("tracked.txt"), "v1\n").expect("write");
    git_ok(&dir, &["add", "tracked.txt"]);
    git_ok(&dir, &["commit", "-q", "-m", "initial"]);

    let status = git_ok(&dir, &["status", "--porcelain"]);
    assert!(status.is_empty(), "clean tree after commit: {status}");

    let log = git_ok(&dir, &["log", "--oneline", "-n", "1"]);
    assert!(log.contains("initial"), "log: {log}");

    write_file(&dir.join("tracked.txt"), "v2\n").expect("write");
    let diff = git_ok(&dir, &["diff", "--", "tracked.txt"]);
    assert!(
        diff.contains("+v2"),
        "diff should show the new line: {diff}"
    );

    let status = git_ok(&dir, &["status", "--porcelain"]);
    assert!(
        status.contains("tracked.txt"),
        "status should show change: {status}"
    );
}

#[test]
fn git_failure_surfaces_stderr_as_error() {
    let dir = temp_dir("git-err");
    let err = claude_code::tools::git::run(&dir, &["log"])
        .expect_err("log in a non-repository must fail");
    let text = format!("{err:#}");
    assert!(!text.is_empty(), "error must carry a message");
}

#[test]
fn git_tool_dispatches_via_args_array() {
    let dir = temp_dir("git-tool");
    let tools = ToolSet::new(&dir);

    tools
        .execute("git", &serde_json::json!({"args": ["init", "-q"]}))
        .expect("git init via tool");
    let out = tools
        .execute(
            "git",
            &serde_json::json!({"args": ["status", "--porcelain"]}),
        )
        .expect("git status via tool");
    assert!(out.contains("exit_code: 0"), "git status result: {out}");
}

#[test]
fn shell_output_display_contains_all_fields() {
    let out = ShellOutput {
        stdout: "out-line\n".into(),
        stderr: "err-line\n".into(),
        exit_code: 3,
    };
    let text = out.to_string();
    assert!(text.contains("out-line"));
    assert!(text.contains("err-line"));
    assert!(text.contains("exit_code: 3"));
}
