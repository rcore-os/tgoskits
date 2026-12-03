//! Black-box CLI behavior: Lv1 flags, Lv2 `run`, Lv3 `tui` guard.
//!
//! Every spawn pins stdin to `/dev/null` so a TUI launch can never hang the
//! suite, and the binary is resolved relative to the test executable (or
//! `CLAUDE_CODE_BIN`) so the identical tests run on Linux and in StarryOS.

use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

fn claude_code_bin() -> PathBuf {
    if let Ok(path) = std::env::var("CLAUDE_CODE_BIN") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current executable");
    // <target>/<profile>/deps/<test> → <target>/<profile>/claude-code
    if let Some(profile) = exe.parent().and_then(|dir| dir.parent()) {
        let sibling = profile.join("claude-code");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from(env!("CARGO_BIN_EXE_claude-code"))
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(claude_code_bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn claude-code")
}

#[test]
fn cli_version_prints_name_and_version() {
    let output = run_cli(&["--version"]);
    assert!(output.status.success(), "--version must exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("claude-code {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(stdout.trim(), expected, "version output: {stdout}");
}

#[test]
fn cli_help_lists_both_modes_and_exits_zero() {
    let output = run_cli(&["--help"]);
    assert!(output.status.success(), "--help must exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage:"), "help: {stdout}");
    assert!(stdout.contains("Claude Code"), "help: {stdout}");
    assert!(
        stdout.contains("run"),
        "help must document the run subcommand: {stdout}"
    );
    assert!(
        stdout.contains("tui"),
        "help must document the tui subcommand: {stdout}"
    );
}

#[test]
fn cli_run_with_mock_prints_mock_response_and_exits_zero() {
    let output = run_cli(&["run", "--mock", "write a greeting"]);
    assert!(
        output.status.success(),
        "run --mock must exit 0: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("MOCK_CLAUDE_RESPONSE"),
        "stdout should be the mock answer: {stdout}"
    );
}

#[test]
fn cli_run_mock_is_deterministic_across_invocations() {
    let first = run_cli(&["run", "--mock", "same prompt"]);
    let second = run_cli(&["run", "--mock", "same prompt"]);
    assert_eq!(first.stdout, second.stdout, "mock output must be fixed");
    assert!(first.status.success() && second.status.success());
}

#[test]
fn cli_run_help_documents_prompt_and_options() {
    let output = run_cli(&["run", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("PROMPT") || stdout.contains("prompt"),
        "run help: {stdout}"
    );
    assert!(stdout.contains("--max-turns"), "run help: {stdout}");
    assert!(stdout.contains("--workdir"), "run help: {stdout}");
}

#[test]
fn cli_tui_without_a_terminal_fails_with_guidance() {
    let output = run_cli(&["tui"]);
    assert!(
        !output.status.success(),
        "tui on a non-tty must not pretend to succeed"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requires a terminal"),
        "stderr should explain the tty requirement: {stderr}"
    );
    assert!(
        stderr.contains("claude-code run"),
        "stderr should point at the non-interactive path: {stderr}"
    );
}

#[test]
fn cli_unknown_flag_is_a_clean_clap_error() {
    let output = run_cli(&["--definitely-not-a-flag"]);
    assert!(!output.status.success(), "unknown flags must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unexpected"), "clap error text: {stderr}");
    assert!(
        !stderr.contains("panicked"),
        "CLI misuse must not panic: {stderr}"
    );
}

#[test]
fn cli_run_rejects_empty_prompt_with_clean_error() {
    // An empty positional would be a clap error (missing argument).
    let output = run_cli(&["run"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked"),
        "missing arg must not panic: {stderr}"
    );
}
