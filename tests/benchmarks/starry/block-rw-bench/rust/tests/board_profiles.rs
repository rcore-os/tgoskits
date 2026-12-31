use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

const ORANGEPI_PROFILE: &str = include_str!("../../board-orangepi-5-plus.toml");
const LICHEERV_NANO_PROFILE: &str = include_str!("../../board-licheerv-nano-sg2002.toml");
const AKA_00_PROFILE: &str = include_str!("../../board-aka-00-sg2002.toml");
const VISIONFIVE2_PROFILE: &str = include_str!("../../board-visionfive2.toml");
const PHYTIUMPI_PROFILE: &str = include_str!("../../board-phytiumpi.toml");
const RK3568_PROFILE: &str = include_str!("../../board-roc-rk3568-pc.toml");
const ROCK4D_PROFILE: &str = include_str!("../../board-rock-4d.toml");
const JL_LSGD2K10_PROFILE: &str = include_str!("../../board-jl-lsgd2k10.toml");
const INIT_SCRIPT: &str = include_str!("../../init.sh");
const SUCCESS_MARKER: &str = "TEST_BLOCK_RW_BENCH_PASSED";
const FAILURE_MARKER: &str = "TEST_BLOCK_RW_BENCH_SESSION_FAILED";
const SYNC_EVENT: &str = "TEST_BLOCK_RW_BENCH_SYNC_RETURNING";

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("block-rw-bench-init-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_init_script(prelude: &str, env: &[(&str, &Path)]) -> Output {
    let mut child = Command::new("dash")
        .arg("-s")
        .envs(env.iter().map(|(key, value)| (*key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let script = format!("{prelude}\n{INIT_SCRIPT}");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn run_staged_helper(dir: &Path, sync_status: &str) -> Output {
    let staged = dir.join("staged-helper");
    fs::write(
        &staged,
        "#!/bin/sh\nprintf '%s\\n' \"$BLOCK_RW_BENCH_SUCCESS_MARKER\"\n",
    )
    .unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();

    run_init_script(
        r#"
ip() {
  printf invoked > "$BLOCK_RW_BENCH_IP_PROBE"
  return 1
}
cp() {
  printf invoked > "$BLOCK_RW_BENCH_COPY_PROBE"
  return 1
}
sync() {
  printf '%s\n' "$BLOCK_RW_BENCH_SYNC_EVENT"
  return "$BLOCK_RW_BENCH_SYNC_STATUS"
}
"#,
        &[
            ("BLOCK_RW_BENCH_STAGED_PROGRAM", &staged),
            ("BLOCK_RW_BENCH_PROGRAM", &dir.join("program")),
            ("BLOCK_RW_BENCH_WORKDIR", &dir.join("work")),
            ("BLOCK_RW_BENCH_IP_PROBE", &dir.join("ip-probe")),
            ("BLOCK_RW_BENCH_COPY_PROBE", &dir.join("copy-probe")),
            ("BLOCK_RW_BENCH_DOWNLOAD_ATTEMPTS", Path::new("0")),
            ("BLOCK_RW_BENCH_SUCCESS_MARKER", Path::new(SUCCESS_MARKER)),
            ("BLOCK_RW_BENCH_SYNC_EVENT", Path::new(SYNC_EVENT)),
            ("BLOCK_RW_BENCH_SYNC_STATUS", Path::new(sync_status)),
        ],
    )
}

#[test]
fn linux_staged_helper_reports_success_once_after_sync_without_probing_network() {
    let dir = TestDir::new();
    let output = run_staged_helper(dir.path(), "0");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<_> = stdout.lines().collect();
    let sync_line = lines
        .iter()
        .rposition(|&line| line == SYNC_EVENT)
        .unwrap_or_else(|| panic!("the staged run must reach sync: {stdout}"));
    let success_count = lines.iter().filter(|&&line| line == SUCCESS_MARKER).count();
    assert_eq!(success_count, 1, "expected one success verdict: {stdout}");
    assert!(
        lines[sync_line + 1..].contains(&SUCCESS_MARKER),
        "expected success after sync: {stdout}"
    );
    assert!(
        !lines.contains(&FAILURE_MARKER),
        "unexpected failure verdict: {stdout}"
    );
    assert!(
        !dir.path().join("ip-probe").exists(),
        "the Starry path must not preflight with `ip`"
    );
    assert!(
        !dir.path().join("copy-probe").exists(),
        "a staged helper must execute in place instead of being copied"
    );
}

#[test]
fn linux_staged_helper_reports_failure_when_sync_fails() {
    let dir = TestDir::new();
    let output = run_staged_helper(dir.path(), "1");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "the board runner takes its verdict from stdout: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.lines().any(|line| line == SYNC_EVENT),
        "the staged run must reach sync: {stdout}"
    );
    assert!(
        !stdout.lines().any(|line| line == SUCCESS_MARKER),
        "failed sync produced a success verdict: {stdout}"
    );
    assert!(
        stdout.lines().any(|line| line == FAILURE_MARKER),
        "missing failure verdict: {stdout}"
    );
}

#[test]
fn paired_benchmark_rejects_the_staged_helper_when_the_session_asset_is_missing() {
    let dir = TestDir::new();
    let staged = dir.path().join("staged-helper");
    let staged_probe = dir.path().join("staged-ran");
    let workdir = dir.path().join("work");
    fs::write(
        &staged,
        concat!(
            "#!/bin/sh\n",
            "printf invoked > \"$BLOCK_RW_BENCH_STAGED_PROBE\"\n",
            "printf '%s\\n' \"$BLOCK_RW_BENCH_SUCCESS_MARKER\"\n",
        ),
    )
    .unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();

    let output = run_init_script(
        "",
        &[
            ("TG_BENCH_OS", Path::new("starry")),
            ("BLOCK_RW_BENCH_STAGED_PROGRAM", &staged),
            ("BLOCK_RW_BENCH_STAGED_PROBE", &staged_probe),
            ("BLOCK_RW_BENCH_WORKDIR", &workdir),
            ("BLOCK_RW_BENCH_DOWNLOAD_ATTEMPTS", Path::new("0")),
            ("BLOCK_RW_BENCH_ROOT_DEVICE", Path::new("/dev/test-root")),
            ("BLOCK_RW_BENCH_CONTROLLER", Path::new("test-controller")),
            ("BLOCK_RW_BENCH_MAX_TRANSFER_BYTES", Path::new("4096")),
            ("BLOCK_RW_BENCH_SUCCESS_MARKER", Path::new(SUCCESS_MARKER)),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !output.status.success() || stdout.lines().any(|line| line == FAILURE_MARKER),
        "paired benchmark must fail when the session asset is missing: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !stdout.lines().any(|line| line == SUCCESS_MARKER),
        "a paired benchmark must not run an unverified staged helper: {stdout}"
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line.starts_with("block-rw-bench: root_device=")),
        "paired mode must leave root_device diagnostics to the Rust helper: {stdout}"
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line.starts_with("block-rw-bench: io_model=")),
        "paired mode must leave io_model diagnostics to the Rust helper: {stdout}"
    );
    assert!(
        !staged_probe.exists(),
        "the staged helper must not execute in paired mode"
    );
    assert!(
        !workdir.exists() || fs::read_dir(&workdir).unwrap().next().is_none(),
        "paired benchmark left temporary files under {}",
        workdir.display()
    );
}

#[test]
fn session_http_retries_are_bounded_and_do_not_probe_with_ip() {
    let dir = TestDir::new();
    let staged = dir.path().join("staged-helper");
    let helper = dir.path().join("session-helper");
    let program = dir.path().join("program");
    let workdir = dir.path().join("work");
    let counter = dir.path().join("curl-count");
    let ip_probe = dir.path().join("ip-probe");
    fs::write(
        &helper,
        "#!/bin/sh\nprintf '%s\\n' \"$BLOCK_RW_BENCH_SUCCESS_MARKER\"\n",
    )
    .unwrap();
    fs::write(&staged, "#!/bin/sh\nprintf '%s\\n' STAGED_HELPER\n").unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();

    let output = run_init_script(
        r#"
ip() {
  printf invoked > "$BLOCK_RW_BENCH_IP_PROBE"
  return 1
}
curl() {
  count=0
  if [ -f "$BLOCK_RW_BENCH_CURL_COUNT" ]; then
    count="$(cat "$BLOCK_RW_BENCH_CURL_COUNT")"
  fi
  count=$(( count + 1 ))
  printf '%s' "$count" > "$BLOCK_RW_BENCH_CURL_COUNT"
  if [ "$count" -lt 3 ]; then
    return 1
  fi
  while [ "$#" -gt 0 ]; do
    if [ "$1" = "-o" ]; then
      shift
      cp "$BLOCK_RW_BENCH_FAKE_HELPER" "$1"
      return
    fi
    shift
  done
  return 1
}
"#,
        &[
            ("BLOCK_RW_BENCH_STAGED_PROGRAM", &staged),
            ("BLOCK_RW_BENCH_PROGRAM", &program),
            ("BLOCK_RW_BENCH_WORKDIR", &workdir),
            ("BLOCK_RW_BENCH_CURL_COUNT", &counter),
            ("BLOCK_RW_BENCH_FAKE_HELPER", &helper),
            ("BLOCK_RW_BENCH_IP_PROBE", &ip_probe),
            ("BLOCK_RW_BENCH_DOWNLOAD_ATTEMPTS", Path::new("3")),
            ("BLOCK_RW_BENCH_DOWNLOAD_RETRY_SECONDS", Path::new("0")),
            (
                "BLOCK_RW_BENCH_SUCCESS_MARKER",
                Path::new("TEST_BLOCK_RW_BENCH_PASSED"),
            ),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout
            .lines()
            .any(|line| line == "TEST_BLOCK_RW_BENCH_PASSED")
    );
    assert_eq!(fs::read_to_string(counter).unwrap(), "3");
    assert!(!ip_probe.exists(), "download retries must not invoke `ip`");
}

#[test]
fn rk3568_rejects_staged_helper_after_session_http_retries() {
    let dir = TestDir::new();
    let staged = dir.path().join("staged-helper");
    fs::write(&staged, "#!/bin/sh\necho TEST_BLOCK_RW_BENCH_PASSED\n").unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
    let policy = RK3568_PROFILE
        .lines()
        .find(|line| line.starts_with("export BLOCK_RW_BENCH_REQUIRE_SESSION="))
        .unwrap_or_default();
    let program = dir.path().join("program");
    let workdir = dir.path().join("work");
    let counter = dir.path().join("curl-count");

    let prelude = r#"
curl() {
  count=0
  if [ -f "$BLOCK_RW_BENCH_CURL_COUNT" ]; then
    count="$(cat "$BLOCK_RW_BENCH_CURL_COUNT")"
  fi
  count=$(( count + 1 ))
  printf '%s' "$count" > "$BLOCK_RW_BENCH_CURL_COUNT"
  if [ "$count" -eq 2 ]; then
    printf 'root@starry:/root # '
  fi
  return 1
}
"#;
    let output = run_init_script(
        &format!("{policy}\n{prelude}"),
        &[
            ("TG_BENCH_OS", Path::new("")),
            ("BLOCK_RW_BENCH_REQUIRE_SESSION", Path::new("0")),
            ("BLOCK_RW_BENCH_STAGED_PROGRAM", &staged),
            ("BLOCK_RW_BENCH_PROGRAM", &program),
            ("BLOCK_RW_BENCH_WORKDIR", &workdir),
            ("BLOCK_RW_BENCH_CURL_COUNT", &counter),
            ("BLOCK_RW_BENCH_DOWNLOAD_ATTEMPTS", Path::new("2")),
            ("BLOCK_RW_BENCH_DOWNLOAD_RETRY_SECONDS", Path::new("0")),
            (
                "BLOCK_RW_BENCH_SUCCESS_MARKER",
                Path::new("TEST_BLOCK_RW_BENCH_PASSED"),
            ),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout
            .lines()
            .any(|line| line == "TEST_BLOCK_RW_BENCH_SESSION_FAILED")
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line == "TEST_BLOCK_RW_BENCH_PASSED"),
        "a stale helper must never produce the workload success marker"
    );
    assert_eq!(fs::read_to_string(counter).unwrap(), "2");
}

#[test]
fn board_profiles_require_the_uploaded_session_helper() {
    for (board, profile) in [
        ("OrangePi", ORANGEPI_PROFILE),
        ("LicheeRV Nano", LICHEERV_NANO_PROFILE),
        ("AKA-00", AKA_00_PROFILE),
        ("VisionFive2", VISIONFIVE2_PROFILE),
        ("PhytiumPi", PHYTIUMPI_PROFILE),
        ("ROC-RK3568-PC", RK3568_PROFILE),
        ("Rock-4D", ROCK4D_PROFILE),
        ("JL-LSGD2K10", JL_LSGD2K10_PROFILE),
    ] {
        assert!(
            !profile.contains("BLOCK_RW_BENCH_INLINE_FALLBACK"),
            "{board} must not turn a missing session helper into another successful workload"
        );
        assert!(
            !profile.contains("BLOCK_RW_BENCH_NETWORK_WAIT_SECONDS"),
            "{board} must not use an `ip`-based network preflight"
        );
        assert!(
            profile.contains("_SESSION_FAILED"),
            "{board} must classify an unavailable session helper as failure"
        );
    }

    assert!(
        !INIT_SCRIPT.contains("run_inline_fallback"),
        "the board test must have one success-producing workload"
    );
    assert!(
        !INIT_SCRIPT.contains("ip -4"),
        "the board test must retry the actual transfer instead of guessing network readiness"
    );
    assert!(INIT_SCRIPT.contains("BLOCK_RW_BENCH_STAGED_PROGRAM"));
    assert!(INIT_SCRIPT.contains("BLOCK_RW_BENCH_DOWNLOAD_ATTEMPTS"));
}
