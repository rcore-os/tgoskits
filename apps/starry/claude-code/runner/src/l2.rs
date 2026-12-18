//! Level 2 non-interactive single-task scenario (`Write` -> `Bash` -> `end_turn`).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    json::Value,
    mock::{MockRequest, MockResponse, MockServer, ToolCall, ToolResult},
};

const API_KEY: &str = "sk-ant-test-dummy";
const WRITE_TOOL_ID: &str = "toolu_l2_write_1";
const BASH_TOOL_ID: &str = "toolu_l2_bash_2";
const EXPECTED_HELLO_OK: &str = "CLAUDE_L2_HELLO_OK";
const EXPECTED_TASK_DONE: &str = "CLAUDE_L2_TASK_DONE";
const EXPECTED_HELLO_C: &str = "#include <stdio.h>\nint main(void) {\n    \
                                printf(\"CLAUDE_L2_HELLO_OK\\n\");\n    return 0;\n}\n";

struct WorkdirGuard(PathBuf);

impl WorkdirGuard {
    fn create(override_root: Option<PathBuf>) -> Result<Self, String> {
        let abs = match override_root {
            Some(root) => {
                let abs = if root.is_absolute() {
                    root
                } else {
                    std::env::current_dir()
                        .map_err(|e| format!("current_dir: {e}"))?
                        .join(root)
                };
                fs::create_dir(&abs).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        format!("refusing to use existing workdir {}", abs.display())
                    } else {
                        format!("create {}: {e}", abs.display())
                    }
                })?;
                abs
            }
            None => Self::create_unique_in(Path::new("/var/tmp"), "claude-l2")?,
        };
        let guard = Self(abs);
        for sub in ["home", "work"] {
            let p = guard.0.join(sub);
            fs::create_dir(&p).map_err(|e| format!("create {}: {e}", p.display()))?;
        }
        Ok(guard)
    }

    fn create_unique_in(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent {}: {e}", parent.display()))?;
        let pid = std::process::id();
        for seq in 0..64u32 {
            let candidate = parent.join(format!("{prefix}-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create {}: {e}", candidate.display())),
            }
        }
        Err(format!(
            "failed to allocate unique workdir under {}",
            parent.display()
        ))
    }
}

impl Drop for WorkdirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shell_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn bad_req(msg: impl Into<String>) -> MockResponse {
    MockResponse::JsonError {
        status: 400,
        message: msg.into(),
    }
}

fn find_result<'a>(results: &'a [ToolResult], id: &str) -> Option<&'a ToolResult> {
    results.iter().rfind(|item| item.tool_use_id == id)
}

fn handle_l2_request(req: &MockRequest, hello_c: &Path, hello_bin: &Path) -> MockResponse {
    if req.method != "POST" || req.path != "/v1/messages" {
        return MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        };
    }
    if !req.stream {
        return bad_req("expected stream=true");
    }
    if req.headers.get("anthropic-version").map(String::as_str) != Some("2023-06-01") {
        return bad_req("missing/unexpected anthropic-version header");
    }
    if req
        .body_json
        .get("messages")
        .and_then(Value::as_array)
        .is_none()
    {
        return bad_req("missing messages array");
    }
    if !req.tools.iter().any(|t| t == "Write") || !req.tools.iter().any(|t| t == "Bash") {
        return bad_req(format!("missing Write/Bash in tools: {:?}", req.tools));
    }
    if req.tool_results.is_empty() {
        return MockResponse::ToolUse(ToolCall {
            id: WRITE_TOOL_ID.into(),
            name: "Write".into(),
            input: Value::obj([
                ("file_path", hello_c.to_string_lossy().into_owned().into()),
                ("content", EXPECTED_HELLO_C.into()),
            ]),
        });
    }
    match (
        find_result(&req.tool_results, WRITE_TOOL_ID),
        find_result(&req.tool_results, BASH_TOOL_ID),
    ) {
        (Some(wr), None) if !wr.is_error => MockResponse::ToolUse(ToolCall {
            id: BASH_TOOL_ID.into(),
            name: "Bash".into(),
            input: Value::obj([(
                "command",
                format!(
                    "gcc {} -o {} && {}",
                    shell_quote(hello_c),
                    shell_quote(hello_bin),
                    shell_quote(hello_bin)
                )
                .into(),
            )]),
        }),
        (Some(wr), Some(br))
            if !wr.is_error && !br.is_error && br.content.contains(EXPECTED_HELLO_OK) =>
        {
            MockResponse::Text(EXPECTED_TASK_DONE.into())
        }
        _ => bad_req(format!(
            "unexpected L2 tool_results: {:?}",
            req.tool_results
        )),
    }
}

fn verify_disk_artifacts(hello_c: &Path, hello_bin: &Path) -> Result<(), String> {
    let written =
        fs::read_to_string(hello_c).map_err(|e| format!("read {}: {e}", hello_c.display()))?;
    if written != EXPECTED_HELLO_C {
        return Err(format!(
            "hello.c mismatch:\nexpected:\n{EXPECTED_HELLO_C}\ngot:\n{written}"
        ));
    }
    if !hello_bin.is_file() {
        return Err(format!(
            "compiled binary missing at {}",
            hello_bin.display()
        ));
    }
    let out = Command::new(hello_bin)
        .output()
        .map_err(|e| format!("exec {}: {e}", hello_bin.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} exited with {}",
            hello_bin.display(),
            out.status
        ));
    }
    let bin_stdout = String::from_utf8_lossy(&out.stdout);
    if bin_stdout != format!("{EXPECTED_HELLO_OK}\n") {
        return Err(format!("binary output mismatch: {bin_stdout:?}"));
    }
    Ok(())
}

/// Runs the Level 2 non-interactive 3-turn task (`Write` -> `Bash` -> `end_turn`).
pub fn run_l2(workdir_override: Option<PathBuf>, claude_bin: &str) -> Result<(), String> {
    let guard = WorkdirGuard::create(workdir_override)?;
    println!("L2 workdir: {}", guard.0.display());

    let work_dir = guard.0.join("work");
    let (hello_c, hello_bin) = (work_dir.join("hello.c"), work_dir.join("hello"));
    let (c_mock, bin_mock) = (hello_c.clone(), hello_bin.clone());
    let server = MockServer::start(API_KEY, move |req| {
        handle_l2_request(req, &c_mock, &bin_mock)
    })?;
    let base_url = format!("http://127.0.0.1:{}", server.port());
    let path_env =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin:/sbin".into());
    let prompt = format!(
        "Write a C program hello.c in {}, compile it with gcc, run it, and report the output.",
        work_dir.display()
    );

    let mut cmd = Command::new(claude_bin);
    cmd.current_dir(&work_dir);
    for key in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "ANTHROPIC_AUTH_TOKEN",
    ] {
        cmd.env_remove(key);
    }
    let output = cmd
        .env("HOME", guard.0.join("home"))
        .envs([
            ("PATH", path_env.as_str()),
            ("SHELL", "/bin/bash"),
            ("NO_PROXY", "127.0.0.1,localhost"),
            ("no_proxy", "127.0.0.1,localhost"),
            ("ANTHROPIC_BASE_URL", &base_url),
            ("ANTHROPIC_API_KEY", API_KEY),
            ("DISABLE_AUTOUPDATER", "1"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("DISABLE_TELEMETRY", "1"),
            ("DISABLE_ERROR_REPORTING", "1"),
            ("IS_SANDBOX", "1"),
        ])
        .args([
            "--tools",
            "Bash,Read,Edit,Write,Glob,Grep,WebFetch",
            "-p",
            "--permission-mode",
            "bypassPermissions",
            &prompt,
        ])
        .output()
        .map_err(|e| format!("launch {claude_bin}: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stats_res = server.shutdown();
    if !output.status.success() {
        return Err(format!(
            "claude exited {}\nstdout:\n{stdout}\nstderr:\n{stderr}\nmock={stats_res:?}",
            output.status
        ));
    }
    if !stdout.contains(EXPECTED_TASK_DONE) {
        return Err(format!(
            "stdout missing '{EXPECTED_TASK_DONE}':\n{stdout}\nstderr:\n{stderr}"
        ));
    }

    verify_disk_artifacts(&hello_c, &hello_bin)?;
    let s = stats_res?;
    if (
        s.total_requests,
        s.sse_responses,
        s.auth_verified,
        s.tool_calls_emitted,
        s.tool_results_received,
        s.tool_errors_received,
    ) != (3, 3, 3, 2, 2, 0)
    {
        return Err(format!("L2 MockStats mismatch: {s:?}"));
    }
    println!(
        "L2_MOCK_STATS: total_requests={} sse_responses={} auth_verified={} tool_calls_emitted={} \
         tool_results_received={} tool_errors_received={}",
        s.total_requests,
        s.sse_responses,
        s.auth_verified,
        s.tool_calls_emitted,
        s.tool_results_received,
        s.tool_errors_received
    );
    println!("STARRY_CLAUDE_CODE_L2_PASSED");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_spaces_and_single_quotes() {
        assert_eq!(
            shell_quote(Path::new("/tmp/a b/c'd.c")),
            "'/tmp/a b/c'\\''d.c'"
        );
    }

    #[test]
    fn workdir_guard_refuses_existing_directory_without_deleting_contents() {
        let base =
            std::env::temp_dir().join(format!("claude-l2-test-existing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create temp test dir");
        let sentinel = base.join("keep.txt");
        fs::write(&sentinel, b"do-not-delete").expect("write sentinel");

        let err = WorkdirGuard::create(Some(base.clone()))
            .err()
            .expect("existing workdir must be rejected");
        assert!(err.contains("refusing to use existing workdir"), "{err}");
        assert_eq!(
            fs::read(&sentinel).expect("sentinel must remain intact"),
            b"do-not-delete"
        );

        fs::remove_dir_all(&base).expect("cleanup temp test dir");
    }

    #[test]
    fn workdir_guard_creates_and_cleans_only_new_directory() {
        let parent =
            std::env::temp_dir().join(format!("claude-l2-test-new-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&parent).expect("create parent");
        let sibling = parent.join("sibling.txt");
        fs::write(&sibling, b"untouched").expect("write sibling");

        let target = parent.join("run-dir");
        {
            let guard = WorkdirGuard::create(Some(target.clone())).expect("create fresh workdir");
            assert!(guard.0.join("home").is_dir());
            assert!(guard.0.join("work").is_dir());
        }
        assert!(!target.exists(), "owned workdir must be removed on drop");
        assert_eq!(
            fs::read(&sibling).expect("sibling file must remain intact"),
            b"untouched"
        );

        fs::remove_dir_all(&parent).expect("cleanup parent");
    }

    #[test]
    fn workdir_guard_unique_default_skips_collision() {
        let parent =
            std::env::temp_dir().join(format!("claude-l2-test-unique-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent);
        let occupied = parent.join(format!("claude-l2-{}-0", std::process::id()));
        fs::create_dir_all(&occupied).expect("create occupied dir");
        let sentinel = occupied.join("keep.txt");
        fs::write(&sentinel, b"occupied").expect("write occupied sentinel");

        let allocated =
            WorkdirGuard::create_unique_in(&parent, "claude-l2").expect("allocate unique dir");
        assert_eq!(
            allocated,
            parent.join(format!("claude-l2-{}-1", std::process::id()))
        );
        assert!(allocated.is_dir());
        assert_eq!(
            fs::read(&sentinel).expect("occupied dir sentinel must stay"),
            b"occupied"
        );

        fs::remove_dir_all(&parent).expect("cleanup parent");
    }
}
