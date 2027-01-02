//! End-to-end tests for the dimension framework against the fake agent.
//!
//! Each test drives a real [`MockServer`] and a real fake-agent process through
//! [`run_agent`], then asserts the real side effects the dimensions promise.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use harness_suite::{
    adapter::manifest::{AgentManifest, ToolSpec},
    core::{
        dimension::{DimResult, Status},
        run_shell,
        runner::{RunOptions, run_agent},
    },
    mock::json::Json,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temp directory removed when the test ends.
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "harness-suite-dimensions-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fake_manifest() -> AgentManifest {
    let text = include_str!("../../adapters/fake/adapter.json");
    AgentManifest::parse(&Json::parse(text).expect("manifest json")).expect("fake manifest")
}

fn fake_adapter_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/fake")
}

fn suite_bin_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_fake-agent"))
        .parent()
        .expect("fake-agent binary has a parent directory")
        .to_path_buf()
}

fn suite_registry() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents.json")
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_harness-suite"))
        .args(args)
        .output()
        .expect("run harness-suite")
}

/// Run exactly `dim` for the fake agent and return its single matrix row.
fn run_fake_dimension(temp: &TempRoot, dim: &str) -> DimResult {
    let manifest = fake_manifest();
    let base = temp.path().join("base");
    let mut results = run_agent(
        &manifest,
        &RunOptions {
            adapter_dir: &fake_adapter_dir(),
            suite_bin_dir: &suite_bin_dir(),
            base_workdir: &base,
            only_dim: Some(dim),
        },
    );
    assert_eq!(results.len(), 1, "expected exactly one result for {dim}");
    results.remove(0)
}

#[test]
fn d1_fs_fake_agent_edits_file_and_passes() {
    let temp = TempRoot::new();
    let result = run_fake_dimension(&temp, "D1_FS");

    assert_eq!(result.id, "D1_FS");
    assert_eq!(result.status, Status::Pass, "detail: {}", result.detail);
    assert!(result.requests >= 5, "requests: {}", result.requests);
    assert_eq!(result.tool_calls, 4);
    assert_eq!(result.tool_results, 4);
    assert_eq!(result.tool_errors, 0);

    let path = temp
        .path()
        .join("base")
        .join("D1_FS")
        .join("work")
        .join("d1.txt");
    let bytes = fs::read(&path).expect("d1.txt exists on disk");
    assert_eq!(bytes, "你好\n".as_bytes());
}

#[test]
fn d2_shell_fake_agent_compiles_and_runs() {
    let temp = TempRoot::new();
    let result = run_fake_dimension(&temp, "D2_SHELL");

    assert_eq!(result.id, "D2_SHELL");
    assert_eq!(result.status, Status::Pass, "detail: {}", result.detail);
    assert!(
        result.detail.contains("HELLO"),
        "detail should mention the artifact output: {}",
        result.detail
    );

    let workdir = temp.path().join("base").join("D2_SHELL").join("work");
    let output = run_shell(&workdir, "./hello").expect("run hello artifact");
    assert!(output.status.success(), "artifact exit: {}", output.status);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "HELLO\n");
}

#[test]
fn d3_search_fake_agent_finds_symbol_and_excludes_noise() {
    let temp = TempRoot::new();
    let result = run_fake_dimension(&temp, "D3_SEARCH");

    assert_eq!(result.id, "D3_SEARCH");
    assert_eq!(result.status, Status::Pass, "detail: {}", result.detail);
    assert!(
        result.detail.contains("d3 done"),
        "detail should carry the terminal marker: {}",
        result.detail
    );
    assert_eq!(result.tool_calls, 1);
    assert_eq!(result.tool_results, 1);
    assert_eq!(result.tool_errors, 0);

    // Independent check: re-run the exact search after the session and require
    // one hit, in src/lib.rs only.
    let workdir = temp.path().join("base").join("D3_SEARCH").join("work");
    let output =
        run_shell(&workdir, "grep -rn \"harness_unique_symbol_9f3c\" .").expect("run grep");
    assert!(output.status.success(), "grep exit: {}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "grep output: {stdout}");
    assert!(lines[0].contains("src/lib.rs"), "{}", lines[0]);
    assert!(!stdout.contains("src/noise.rs"), "decoy matched: {stdout}");
    assert!(
        !stdout.contains("tests/other.rs"),
        "decoy matched: {stdout}"
    );
}

#[test]
fn d4_git_fake_agent_creates_two_commits_and_clean_tree() {
    let temp = TempRoot::new();
    let result = run_fake_dimension(&temp, "D4_GIT");

    assert_eq!(result.id, "D4_GIT");
    assert_eq!(result.status, Status::Pass, "detail: {}", result.detail);
    assert!(
        result.detail.contains("d4 done"),
        "detail should carry the terminal marker: {}",
        result.detail
    );
    assert_eq!(result.tool_calls, 4);
    assert_eq!(result.tool_errors, 0);

    // Independent checks against the real repository.
    let workdir = temp.path().join("base").join("D4_GIT").join("work");
    let count = run_shell(&workdir, "git rev-list --count HEAD").expect("run git count");
    assert!(count.status.success(), "git count exit: {}", count.status);
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "2");

    let status = run_shell(&workdir, "git status --porcelain").expect("run git status");
    assert!(
        status.status.success(),
        "git status exit: {}",
        status.status
    );
    assert!(
        status.stdout.is_empty(),
        "working tree is dirty: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    assert_eq!(
        fs::read(workdir.join("notes.txt")).expect("notes.txt exists"),
        b"one\ntwo\n"
    );
}

#[test]
fn d5_net_fake_agent_hits_loopback_health_and_echo() {
    let temp = TempRoot::new();
    let result = run_fake_dimension(&temp, "D5_NET");

    assert_eq!(result.id, "D5_NET");
    assert_eq!(result.status, Status::Pass, "detail: {}", result.detail);
    assert!(
        result.detail.contains("d5 done"),
        "detail should carry the terminal marker: {}",
        result.detail
    );
    assert_eq!(result.tool_calls, 2);
    assert_eq!(result.tool_errors, 0);

    // The loopback server's own counters are the independent evidence; `run`
    // snapshots them after the session and records them in the detail.
    assert!(
        result.detail.contains("2 hits"),
        "detail should report the server hit count: {}",
        result.detail
    );
    assert!(
        result.detail.contains("`d5`"),
        "detail should report the recorded X-Harness header: {}",
        result.detail
    );
    // 8429bd662 routes the detail through describe_payload so huge stress
    // payloads are summarized instead of dumped; at stress=0 the body is
    // short, so describe_payload renders it Debug-quoted.
    assert!(
        result.detail.contains("\"payload\""),
        "detail should report the echoed body: {}",
        result.detail
    );
}

/// A failing read tool must abort the script, suppress the success marker and
/// therefore FAIL even though the harness itself exits 0.
#[test]
fn d1_script_failure_on_tool_error_fails() {
    let temp = TempRoot::new();
    let mut manifest = fake_manifest();
    manifest.tools.insert(
        "read".into(),
        Some(ToolSpec {
            name: "missing_read_tool".into(),
            input_template: String::new(),
        }),
    );

    let results = run_agent(
        &manifest,
        &RunOptions {
            adapter_dir: &fake_adapter_dir(),
            suite_bin_dir: &suite_bin_dir(),
            base_workdir: &temp.path().join("base"),
            only_dim: Some("D1_FS"),
        },
    );
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert_eq!(result.status, Status::Fail, "detail: {}", result.detail);
    assert_eq!(result.tool_errors, 1);
    assert!(
        result.detail.contains("script failure"),
        "detail should carry the abort reply: {}",
        result.detail
    );
    assert!(
        result.detail.contains("d1 done"),
        "detail should report the missing marker: {}",
        result.detail
    );
}

/// Abort text alongside the success marker and correct side effects must
/// FAIL: the marker alone cannot prove the tool protocol stayed healthy.
#[test]
fn d1_abort_text_with_done_marker_and_side_effects_fails() {
    let temp = TempRoot::new();
    let mut manifest = fake_manifest();
    manifest.launch.cmd = vec![
        "/bin/sh".into(),
        "-c".into(),
        "echo 'd1 script failure: injected'; exec \"{suite_bin_dir}/fake-agent\" --prompt \
         \"{prompt}\" --base-url \"{mock_url}\""
            .into(),
    ];

    let results = run_agent(
        &manifest,
        &RunOptions {
            adapter_dir: &fake_adapter_dir(),
            suite_bin_dir: &suite_bin_dir(),
            base_workdir: &temp.path().join("base"),
            only_dim: Some("D1_FS"),
        },
    );
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert_eq!(result.status, Status::Fail, "detail: {}", result.detail);
    assert!(
        result.detail.contains("d1 script failure"),
        "detail should carry the abort text: {}",
        result.detail
    );
}

/// D2 twin of [`d1_abort_text_with_done_marker_and_side_effects_fails`].
#[test]
fn d2_abort_text_with_done_marker_and_side_effects_fails() {
    let temp = TempRoot::new();
    let mut manifest = fake_manifest();
    manifest.launch.cmd = vec![
        "/bin/sh".into(),
        "-c".into(),
        "echo 'd2 script failure: injected'; exec \"{suite_bin_dir}/fake-agent\" --prompt \
         \"{prompt}\" --base-url \"{mock_url}\""
            .into(),
    ];

    let results = run_agent(
        &manifest,
        &RunOptions {
            adapter_dir: &fake_adapter_dir(),
            suite_bin_dir: &suite_bin_dir(),
            base_workdir: &temp.path().join("base"),
            only_dim: Some("D2_SHELL"),
        },
    );
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert_eq!(result.status, Status::Fail, "detail: {}", result.detail);
    assert!(
        result.detail.contains("d2 script failure"),
        "detail should carry the abort text: {}",
        result.detail
    );
}

#[test]
fn unknown_dimension_exits_with_usage_error() {
    let registry = suite_registry();
    let output = run_cli(&[
        "run",
        "--agent",
        "fake",
        "--dim",
        "D9_BOGUS",
        "--registry",
        registry.to_str().expect("registry path is utf-8"),
    ]);

    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown dimension"), "{stderr}");
    assert!(stderr.contains("D9_BOGUS"), "{stderr}");
    assert!(
        output.stdout.is_empty(),
        "nothing should be printed on usage errors: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn undeclared_dimension_is_skipped_not_green() {
    // A dimension the agent does not declare must surface as SKIP (never as a
    // silent pass). The fixture manifest drops D6_UI from its caps, so D6_UI is
    // undeclared however the UI block is configured.
    let temp = TempRoot::new();
    let manifest_text = include_str!("../../adapters/fake/adapter.json");
    let trimmed = manifest_text.replace(
        "\"caps\": [\"D1_FS\", \"D2_SHELL\", \"D3_SEARCH\", \"D4_GIT\", \"D5_NET\", \"D6_UI\"]",
        "\"caps\": [\"D1_FS\", \"D2_SHELL\", \"D3_SEARCH\", \"D4_GIT\", \"D5_NET\"]",
    );
    assert_ne!(
        trimmed, manifest_text,
        "caps line not found in fake manifest"
    );
    fs::write(temp.path().join("adapter.json"), trimmed).expect("write fixture manifest");
    let registry = temp.path().join("agents.json");
    fs::write(
        &registry,
        r#"{ "agents": [ { "id": "fake", "adapter": "adapter.json", "protocol": "anthropic", "tier": "required", "status": "merged", "owner": "test", "arches": ["x86_64"], "caps": ["D1_FS", "D2_SHELL", "D3_SEARCH", "D4_GIT", "D5_NET"] } ] }"#,
    )
    .expect("write fixture registry");

    let output = run_cli(&[
        "run",
        "--agent",
        "fake",
        "--dim",
        "D6_UI",
        "--registry",
        registry.to_str().expect("registry path is utf-8"),
    ]);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("HARNESS_MATRIX_ROW: fake|D6_UI|SKIP|"),
        "{stdout}"
    );
    assert!(stdout.contains("not declared"), "{stdout}");
    assert!(
        stdout.contains("HARNESS_SUMMARY: passed=0 skipped=1 failed=0"),
        "{stdout}"
    );
}
