//! End-to-end test for `run --json-out`: the CLI must write the per-agent
//! document consumed by `tools/merge.py`, creating parent directories.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use harness_suite::mock::json::Json;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temp directory removed when the test ends.
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "harness-suite-json-out-{}-{}",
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

fn as_str(path: &Path) -> &str {
    path.to_str().expect("test path is utf-8")
}

#[test]
fn run_json_out_writes_per_agent_document() {
    let temp = TempRoot::new();
    let registry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents.json");
    // Nested so the CLI exercises parent-directory creation.
    let json_path = temp.path().join("nested").join("out.json");
    let workdir = temp.path().join("work");

    let output = Command::new(env!("CARGO_BIN_EXE_harness-suite"))
        .args([
            "run",
            "--agent",
            "fake",
            "--dim",
            "D1_FS",
            "--registry",
            as_str(&registry),
            "--workdir",
            as_str(&workdir),
            "--json-out",
            as_str(&json_path),
        ])
        .output()
        .expect("run harness-suite");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains(&format!("HARNESS_JSON_WRITTEN: {}", json_path.display())),
        "stdout: {stdout}"
    );

    let text = fs::read_to_string(&json_path).expect("per-agent json exists");
    let parsed = Json::parse(&text).expect("per-agent json parses");
    assert_eq!(parsed.get("agent").and_then(Json::as_str), Some("fake"));

    let results = parsed
        .get("results")
        .and_then(Json::as_array)
        .expect("results array");
    assert_eq!(results.len(), 1, "json: {text}");
    assert_eq!(results[0].get("id").and_then(Json::as_str), Some("D1_FS"));
    assert_eq!(
        results[0].get("status").and_then(Json::as_str),
        Some("PASS"),
        "json: {text}"
    );

    let summary = parsed.get("summary").expect("summary object");
    assert_eq!(summary.get("passed").and_then(Json::as_i64), Some(1));
    assert_eq!(summary.get("skipped").and_then(Json::as_i64), Some(0));
    assert_eq!(summary.get("failed").and_then(Json::as_i64), Some(0));
}

/// A failing dimension must still produce the JSON document (CI needs the
/// failing rows), while the process exit code reports the failure.
#[test]
fn run_json_out_records_failure_and_exits_nonzero() {
    let temp = TempRoot::new();

    // Break D1's read tool mapping: the fake agent aborts the script and the
    // dimension reports FAIL, exactly like the engine-level regression test.
    let adapter_dir = temp.path().join("adapter");
    fs::create_dir_all(&adapter_dir).expect("create adapter dir");
    let original = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../adapters/fake/adapter.json"),
    )
    .expect("read fake adapter");
    let broken = original.replace("\"read\": \"read_file\"", "\"read\": \"missing_read_tool\"");
    assert_ne!(broken, original, "fake adapter fixture changed shape");
    fs::write(adapter_dir.join("adapter.json"), broken).expect("write broken adapter");

    let registry = temp.path().join("agents.json");
    fs::write(
        &registry,
        r#"{"agents":[{"id":"fake","adapter":"adapter/adapter.json","protocol":"anthropic","tier":"required","status":"merged","caps":["D1_FS"]}]}"#,
    )
    .expect("write registry");

    let json_path = temp.path().join("out.json");
    let workdir = temp.path().join("work");
    let output = Command::new(env!("CARGO_BIN_EXE_harness-suite"))
        .args([
            "run",
            "--agent",
            "fake",
            "--dim",
            "D1_FS",
            "--registry",
            as_str(&registry),
            "--workdir",
            as_str(&workdir),
            "--json-out",
            as_str(&json_path),
        ])
        .output()
        .expect("run harness-suite");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("HARNESS_MATRIX_ROW: fake|D1_FS|FAIL|"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains(&format!("HARNESS_JSON_WRITTEN: {}", json_path.display())),
        "stdout: {stdout}"
    );

    let text = fs::read_to_string(&json_path).expect("json written even on failure");
    let parsed = Json::parse(&text).expect("per-agent json parses");
    let results = parsed
        .get("results")
        .and_then(Json::as_array)
        .expect("results array");
    assert_eq!(results.len(), 1, "json: {text}");
    assert_eq!(
        results[0].get("status").and_then(Json::as_str),
        Some("FAIL"),
        "json: {text}"
    );
    let summary = parsed.get("summary").expect("summary object");
    assert_eq!(summary.get("passed").and_then(Json::as_i64), Some(0));
    assert_eq!(summary.get("failed").and_then(Json::as_i64), Some(1));
}
