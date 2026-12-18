//! End-to-end tests for the CLI adapter driver and the fake agent.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use harness_suite::{
    adapter::{Adapter, manifest::AgentManifest},
    mock::{json::Json, server::MockServer},
    protocol::{MockReply, ModelRequest, ToolCall, protocol_by_id},
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temp directory removed when the test ends.
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "harness-suite-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self(path)
    }

    fn join(&self, part: &str) -> PathBuf {
        self.0.join(part)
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

#[test]
fn fake_agent_help_exits_zero() {
    let output = Command::new(env!("CARGO_BIN_EXE_fake-agent"))
        .arg("--help")
        .output()
        .expect("run fake-agent --help");
    assert!(output.status.success(), "exit: {}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("usage"), "stdout: {stdout}");
}

#[test]
fn selftest_writes_one_file_through_mock() {
    let temp = TempRoot::new();
    let workdir = temp.join("work");
    let home = temp.join("home");
    let target = workdir.join("out.txt");

    let tool_input = format!(
        "{{\"path\":\"{}\",\"content\":\"harness-suite\"}}",
        Json::quote(target.to_string_lossy().as_ref())
    );
    let mut server = MockServer::start(
        protocol_by_id("anthropic").expect("anthropic protocol"),
        Box::new(move |request: &ModelRequest| {
            if request.request_index == 0 {
                MockReply::Tools(vec![ToolCall {
                    id: "call_1".into(),
                    name: "write_file".into(),
                    input_json: tool_input.clone(),
                }])
            } else {
                MockReply::Text("done".into())
            }
        }),
    )
    .expect("start mock server");

    let adapter = Adapter::new(
        fake_manifest(),
        fake_adapter_dir(),
        suite_bin_dir(),
        workdir.clone(),
        home.clone(),
        server.base_url(),
    );
    adapter.prepare().expect("prepare adapter");
    let mut process = adapter.launch("write the file").expect("launch fake agent");
    let status = match process.wait_timeout(Duration::from_secs(30)) {
        Ok(status) => status,
        Err(err) => panic!(
            "agent did not finish: {err}\nstdout: {}\nstderr: {}",
            process.stdout, process.stderr
        ),
    };
    assert!(
        status.success(),
        "agent failed: {status}\nstdout: {}\nstderr: {}",
        process.stdout,
        process.stderr
    );

    let contents = fs::read_to_string(&target).expect("selftest file exists");
    assert_eq!(contents, "harness-suite");

    let stats = server.stats();
    assert_eq!(stats.total_requests, 2);
    assert_eq!(stats.sse_responses, 2);
    assert_eq!(stats.tool_calls_emitted, 1);
    assert_eq!(stats.tool_results_received, 1);
    assert_eq!(stats.tool_errors_received, 0);

    server.stop();
}
