//! D6 interactive dimension over a real PTY: the fake TUI is driven through
//! window sizing, capability queries, two chat turns, `Ctrl-C` draft clearing
//! and the manifest's exit command.

use std::{path::Path, process::Command, time::Duration};

use harness_suite::adapter::manifest::AgentManifest;
use harness_suite::core::{
    dimension::Status,
    runner::{RunOptions, run_agent},
};
use harness_suite::mock::json::Json;
use starry_harness_terminal::{PtySession, has_exact_rule_width, slice_from_offset};

fn fake_manifest() -> AgentManifest {
    let text = include_str!("../../adapters/fake/adapter.json");
    AgentManifest::parse(&Json::parse(text).expect("manifest json")).expect("fake manifest")
}

fn fake_adapter_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/fake")
}

fn suite_bin_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_BIN_EXE_fake-agent"))
        .parent()
        .expect("fake-agent binary has a parent directory")
        .to_path_buf()
}

/// The PTY answers the TUI's startup capability probes and a resize makes it
/// re-render width-fitting chrome at the new terminal width.
#[test]
fn pty_answers_dsr_and_resizes() {
    if !Path::new("/dev/ptmx").exists() {
        return;
    }
    let work = std::env::temp_dir().join(format!("harness-pty-probe-{}", std::process::id()));
    std::fs::create_dir_all(&work).expect("create work dir");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fake-agent"));
    cmd.args(["--tui", "--base-url", "http://127.0.0.1:1"]).current_dir(&work);
    let mut pty = PtySession::spawn(cmd, 40, 120).expect("spawn fake TUI on a PTY");

    pty.wait_until("initial render", Duration::from_secs(10), |s| {
        has_exact_rule_width(s, 120)
    })
    .expect("initial render at 120 cols");

    let queries = pty.query_summary();
    assert!(
        queries.has_cursor_position(),
        "the PTY must answer the TUI's DSR (ESC[6n) probe: {queries:?}"
    );
    assert!(
        queries.has_primary_da1(),
        "the PTY must answer the TUI's DA1 (ESC[c) probe: {queries:?}"
    );
    assert!(
        queries.has_kitty_keyboard(),
        "the PTY must answer the TUI's Kitty keyboard probe: {queries:?}"
    );

    let off = pty.plain_len();
    pty.resize(30, 100).expect("TIOCSWINSZ 120x40 -> 100x30");
    pty.wait_until("resize redraw", Duration::from_secs(10), |s| {
        has_exact_rule_width(slice_from_offset(s, off), 100)
    })
    .expect("TUI re-renders width-fitting chrome at 100 cols");

    drop(pty);
    let _ = std::fs::remove_dir_all(&work);
}

/// The D6 dimension drives the fake TUI end to end: initial render, resize
/// redraw, two scripted turns, Ctrl-C draft clearing and a clean `/exit`.
#[test]
fn d6_fake_tui_two_turns_ctrlc_exit() {
    if !Path::new("/dev/ptmx").exists() {
        return;
    }
    let work = std::env::temp_dir().join(format!("harness-d6-{}", std::process::id()));
    std::fs::create_dir_all(&work).expect("create work dir");

    let manifest = fake_manifest();
    let mut results = run_agent(
        &manifest,
        &RunOptions {
            adapter_dir: &fake_adapter_dir(),
            suite_bin_dir: &suite_bin_dir(),
            base_workdir: &work.join("base"),
            only_dim: Some("D6_UI"),
        },
    );
    assert_eq!(results.len(), 1, "expected exactly one D6_UI row");
    let result = results.remove(0);
    assert_eq!(
        result.status,
        Status::Pass,
        "D6_UI detail: {}",
        result.detail
    );

    let _ = std::fs::remove_dir_all(&work);
}
