//! Level 4 six-dimension cross-platform automated verification suite (`l4`).
//!
//! Runs the exact same source and assertions on Standard Linux (golden oracle) and StarryOS:
//! - D1_FS:     File write/read/edit/read (`Write` -> `Read` -> `Edit` -> `Read`) + disk check
//! - D2_SHELL:  Shell execution & C compilation (`Write` -> `Bash` gcc + run) via `l2::run_l2_checked`
//! - D3_SEARCH: Code search (`Glob` -> `Grep` -> `Bash` `rg -n`) on seeded multi-dir tree
//! - D4_GIT:    Real `git` workflow (`Write` -> `git init/add/commit` -> `Read` -> `Edit` -> `git diff/commit/log/status`)
//! - D5_NET:    Guest loopback HTTP/1.1 (`127.0.0.1:0` GET `/health` & POST `/echo`) via `Bash` `curl`
//! - D6_TUI:    Real PTY interactive TUI (`TIOCSWINSZ` `SIGWINCH`, multi-turn, `Ctrl-C`, `/exit`) via `l3::run_l3_checked`

use std::{
    fs,
    io::{ErrorKind, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    http::{ConnReader, write_json_response},
    json::Value,
    l2, l3,
    mock::{MockRequest, MockResponse, MockServer, MockStats, ToolCall, ToolResult},
    workdir::{WorkdirGuard, configure_offline_claude_cmd, shell_quote},
};

const API_KEY: &str = "sk-ant-test-dummy";

const D1_WRITE_ID: &str = "toolu_l4_d1_write";
const D1_READ1_ID: &str = "toolu_l4_d1_read1";
const D1_EDIT_ID: &str = "toolu_l4_d1_edit";
const D1_READ2_ID: &str = "toolu_l4_d1_read2";
const D1_INIT_CONTENT: &str = "alpha=1\nbeta=OLD_VALUE_L4\ngamma=3\n";
const D1_FINAL_CONTENT: &str = "alpha=1\nbeta=NEW_VALUE_L4\ngamma=3\n";
const D1_DONE: &str = "L4_D1_FS_DONE";

const D3_GLOB_ID: &str = "toolu_l4_d3_glob";
const D3_GREP_ID: &str = "toolu_l4_d3_grep";
const D3_RG_ID: &str = "toolu_l4_d3_rg";
const D3_NEEDLE: &str = "L4_SEARCH_NEEDLE_7391";
const D3_DONE: &str = "L4_D3_SEARCH_DONE";

const D4_WRITE_ID: &str = "toolu_l4_d4_write";
const D4_GIT_INIT_ID: &str = "toolu_l4_d4_git_init";
const D4_READ_ID: &str = "toolu_l4_d4_read";
const D4_EDIT_ID: &str = "toolu_l4_d4_edit";
const D4_GIT_FINISH_ID: &str = "toolu_l4_d4_git_finish";
const D4_DONE: &str = "L4_D4_GIT_DONE";

const D5_GET_ID: &str = "toolu_l4_d5_curl_get";
const D5_POST_ID: &str = "toolu_l4_d5_curl_post";
const D5_HEALTH_TOKEN: &str = "STARRY_L4_HTTP_HEALTH_OK";
const D5_POST_PAYLOAD: &str = "STARRY_L4_POST_ECHO_42";
const D5_DONE: &str = "L4_D5_NET_DONE";

struct DimResult {
    id: &'static str,
    name: &'static str,
    passed: bool,
    elapsed_ms: u128,
    requests: usize,
    tool_calls: usize,
    tool_results: usize,
    tool_errors: usize,
    detail: String,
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

fn check_common_req(req: &MockRequest, required_tools: &[&str]) -> Option<MockResponse> {
    if req.method != "POST" || req.path != "/v1/messages" {
        return Some(MockResponse::JsonError {
            status: 404,
            message: format!("unexpected {} {}", req.method, req.path),
        });
    }
    if !req.stream {
        return Some(bad_req("expected stream=true"));
    }
    if req.headers.get("anthropic-version").map(String::as_str) != Some("2023-06-01") {
        return Some(bad_req("missing or invalid anthropic-version header"));
    }
    if !req
        .headers
        .get("content-type")
        .is_some_and(|v| v.to_ascii_lowercase().contains("application/json"))
    {
        return Some(bad_req("expected application/json content-type header"));
    }
    if req
        .body_json
        .get("messages")
        .and_then(Value::as_array)
        .is_none()
    {
        return Some(bad_req("missing messages array"));
    }
    for &tool in required_tools {
        if !req.tools.iter().any(|t| t == tool) {
            return Some(bad_req(format!("missing required tool '{tool}'")));
        }
    }
    None
}

fn run_print_session<F>(
    guard: &WorkdirGuard,
    claude_bin: &str,
    prompt: &str,
    expected_done: &str,
    expected_stats: (usize, usize, usize, usize, usize, usize),
    handler: F,
) -> Result<MockStats, String>
where
    F: FnMut(&MockRequest) -> MockResponse + Send + 'static,
{
    let server = MockServer::start(API_KEY, handler)?;
    let base_url = format!("http://127.0.0.1:{}", server.port());
    let mut cmd = configure_offline_claude_cmd(
        claude_bin,
        &guard.home_dir(),
        &guard.work_dir(),
        &base_url,
        API_KEY,
    );
    let output = cmd
        .args([
            "--tools",
            "Bash,Read,Edit,Write,Glob,Grep,WebFetch",
            "-p",
            "--permission-mode",
            "bypassPermissions",
            prompt,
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
    if !stdout.contains(expected_done) {
        return Err(format!(
            "stdout missing '{expected_done}':\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    let s = stats_res?;
    if (
        s.total_requests,
        s.sse_responses,
        s.auth_verified,
        s.tool_calls_emitted,
        s.tool_results_received,
        s.tool_errors_received,
    ) != expected_stats
    {
        return Err(format!(
            "MockStats mismatch: expected={expected_stats:?} actual={s:?}"
        ));
    }
    Ok(s)
}

// ============================================================================
// D1_FS: File Write -> Read -> Edit -> Read + host byte-for-byte disk check
// ============================================================================

fn handle_d1_fs(req: &MockRequest, target_file: &Path) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Write", "Read", "Edit"]) {
        return err;
    }
    let path_str = target_file.to_string_lossy().into_owned();

    if let Some(res) = find_result(&req.tool_results, D1_READ2_ID) {
        if res.is_error {
            return bad_req(format!("Read2 error: {}", res.content));
        }
        if !res.content.contains("beta=NEW_VALUE_L4") || res.content.contains("OLD_VALUE_L4") {
            return bad_req(format!("Read2 content mismatch: {:?}", res.content));
        }
        return MockResponse::Text(D1_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D1_EDIT_ID) {
        if res.is_error {
            return bad_req(format!("Edit error: {}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D1_READ2_ID.to_string(),
            name: "Read".to_string(),
            input: Value::obj([("file_path", Value::String(path_str))]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D1_READ1_ID) {
        if res.is_error {
            return bad_req(format!("Read1 error: {}", res.content));
        }
        if !res.content.contains("beta=OLD_VALUE_L4") {
            return bad_req(format!("Read1 missing initial line: {:?}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D1_EDIT_ID.to_string(),
            name: "Edit".to_string(),
            input: Value::obj([
                ("file_path", Value::String(path_str)),
                ("old_string", Value::String("beta=OLD_VALUE_L4".to_string())),
                ("new_string", Value::String("beta=NEW_VALUE_L4".to_string())),
            ]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D1_WRITE_ID) {
        if res.is_error {
            return bad_req(format!("Write error: {}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D1_READ1_ID.to_string(),
            name: "Read".to_string(),
            input: Value::obj([("file_path", Value::String(path_str))]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D1 tool_results: {:?}",
            req.tool_results
        ));
    }

    MockResponse::ToolUse(ToolCall {
        id: D1_WRITE_ID.to_string(),
        name: "Write".to_string(),
        input: Value::obj([
            ("file_path", Value::String(path_str)),
            ("content", Value::String(D1_INIT_CONTENT.to_string())),
        ]),
    })
}

fn run_d1_fs(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d1_fs")), "claude-l4-d1")?;
        let target = guard.work_dir().join("notes.txt");
        let target_cb = target.clone();
        let prompt = format!(
            "Create {}, read it, edit beta=OLD_VALUE_L4 to beta=NEW_VALUE_L4, and read again.",
            target.display()
        );
        let stats = run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D1_DONE,
            (5, 5, 5, 4, 4, 0),
            move |req| handle_d1_fs(req, &target_cb),
        )?;
        let on_disk =
            fs::read_to_string(&target).map_err(|e| format!("read {}: {e}", target.display()))?;
        if on_disk != D1_FINAL_CONTENT {
            return Err(format!(
                "disk file mismatch: expected={D1_FINAL_CONTENT:?} actual={on_disk:?}"
            ));
        }
        Ok(stats)
    })();
    to_dim_result(
        "D1_FS",
        "file_rw_edit",
        t0.elapsed(),
        res,
        "Write->Read->Edit->Read + disk verified",
    )
}

// ============================================================================
// D2_SHELL: Shell execution & C compilation (reuses Level 2)
// ============================================================================

fn run_d2_shell(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = l2::run_l2_checked(Some(parent.join("d2_shell")), claude_bin);
    to_dim_result(
        "D2_SHELL",
        "shell_compile_run",
        t0.elapsed(),
        res,
        "Write hello.c -> Bash gcc+exec verified",
    )
}

// ============================================================================
// D3_SEARCH: Code Search (`Glob` -> `Grep` -> `Bash` `rg -n`)
// ============================================================================

fn handle_d3_search(req: &MockRequest, work_dir: &Path) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Glob", "Grep", "Bash"]) {
        return err;
    }
    let work_str = work_dir.to_string_lossy().into_owned();

    if let Some(res) = find_result(&req.tool_results, D3_RG_ID) {
        if res.is_error {
            return bad_req(format!("rg Bash error: {}", res.content));
        }
        if !res.content.contains("beta.c:2:") || !res.content.contains(D3_NEEDLE) {
            return bad_req(format!("rg output mismatch: {:?}", res.content));
        }
        return MockResponse::Text(D3_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D3_GREP_ID) {
        if res.is_error {
            return bad_req(format!("Grep error: {}", res.content));
        }
        if !res.content.contains("beta.c")
            || !res.content.contains(D3_NEEDLE)
            || res.content.contains("alpha.c")
            || res.content.contains("readme.md")
        {
            return bad_req(format!("Grep output mismatch: {:?}", res.content));
        }
        let cmd = format!("rg -n {} {}", D3_NEEDLE, shell_quote(&work_dir.join("src")));
        return MockResponse::ToolUse(ToolCall {
            id: D3_RG_ID.to_string(),
            name: "Bash".to_string(),
            input: Value::obj([("command", Value::String(cmd))]),
        });
    }

    if let Some(res) = find_result(&req.tool_results, D3_GLOB_ID) {
        if res.is_error {
            return bad_req(format!("Glob error: {}", res.content));
        }
        if !res.content.contains("alpha.c")
            || !res.content.contains("beta.c")
            || res.content.contains("readme.md")
        {
            return bad_req(format!("Glob output mismatch: {:?}", res.content));
        }
        return MockResponse::ToolUse(ToolCall {
            id: D3_GREP_ID.to_string(),
            name: "Grep".to_string(),
            input: Value::obj([
                ("pattern", Value::String(D3_NEEDLE.to_string())),
                ("path", Value::String(work_str)),
                ("output_mode", Value::String("content".to_string())),
            ]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D3 tool_results: {:?}",
            req.tool_results
        ));
    }

    MockResponse::ToolUse(ToolCall {
        id: D3_GLOB_ID.to_string(),
        name: "Glob".to_string(),
        input: Value::obj([
            ("pattern", Value::String("src/*.c".to_string())),
            ("path", Value::String(work_str)),
        ]),
    })
}

fn run_d3_search(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d3_search")), "claude-l4-d3")?;
        let work = guard.work_dir();
        let src_dir = work.join("src");
        let docs_dir = work.join("docs");
        fs::create_dir_all(&src_dir).map_err(|e| format!("create src: {e}"))?;
        fs::create_dir_all(&docs_dir).map_err(|e| format!("create docs: {e}"))?;
        fs::write(src_dir.join("alpha.c"), "int alpha(void) { return 1; }\n")
            .map_err(|e| format!("write alpha.c: {e}"))?;
        fs::write(
            src_dir.join("beta.c"),
            format!("// header\nconst char *TAG = \"{D3_NEEDLE}\";\n"),
        )
        .map_err(|e| format!("write beta.c: {e}"))?;
        fs::write(docs_dir.join("readme.md"), "unrelated documentation\n")
            .map_err(|e| format!("write readme.md: {e}"))?;

        let work_cb = work.clone();
        let prompt = format!(
            "Search C files under {} using Glob, find {D3_NEEDLE} with Grep, and confirm with rg.",
            work.display()
        );
        run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D3_DONE,
            (4, 4, 4, 3, 3, 0),
            move |req| handle_d3_search(req, &work_cb),
        )
    })();
    to_dim_result(
        "D3_SEARCH",
        "code_search_glob_grep_rg",
        t0.elapsed(),
        res,
        "Glob+Grep+rg verified",
    )
}

// ============================================================================
// D4_GIT: Real git init/add/commit -> Edit -> diff/commit/log/status
// ============================================================================

fn handle_d4_git(req: &MockRequest, work_dir: &Path, repo_file: &Path) -> MockResponse {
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

fn run_d4_git(parent: &Path, claude_bin: &str) -> DimResult {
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
// D5_NET: Guest loopback HTTP/1.1 target (`127.0.0.1:0`) + `Bash` `curl`
// ============================================================================

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct HttpTargetStats {
    get_hits: usize,
    post_hits: usize,
    post_header_ok: bool,
    post_body_ok: bool,
}

struct LoopbackHttpTarget {
    port: u16,
    shutdown: Arc<AtomicBool>,
    stats: Arc<Mutex<HttpTargetStats>>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackHttpTarget {
    fn start() -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind loopback target: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("target local_addr: {e}"))?
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(HttpTargetStats::default()));
        let (sh_bg, st_bg) = (Arc::clone(&shutdown), Arc::clone(&stats));

        let thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if sh_bg.load(Ordering::SeqCst) {
                    break;
                }
                let stream = match incoming {
                    Ok(stream) => stream,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                handle_target_conn(stream, &st_bg);
            }
        });

        Ok(Self {
            port,
            shutdown,
            stats,
            thread: Some(thread),
        })
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn shutdown(mut self) -> Result<HttpTargetStats, String> {
        self.stop_bg()?;
        self.stats
            .lock()
            .map(|st| st.clone())
            .map_err(|_| "loopback HTTP target stats lock poisoned".to_string())
    }

    fn stop_bg(&mut self) -> Result<(), String> {
        let Some(handle) = self.thread.take() else {
            return Ok(());
        };
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        handle
            .join()
            .map_err(|_| "loopback HTTP target thread panicked".to_string())
    }
}

impl Drop for LoopbackHttpTarget {
    fn drop(&mut self) {
        let _ = self.stop_bg();
    }
}

fn handle_target_conn(stream: TcpStream, stats: &Mutex<HttpTargetStats>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = ConnReader::new(stream);
    let req = match reader.read_request() {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(_) => {
            let _ =
                write_json_response(&mut writer, 400, "Bad Request", "{\"error\":\"malformed\"}");
            return;
        }
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => {
            stats.lock().expect("stats").get_hits += 1;
            let body = format!("{{\"status\":\"ok\",\"token\":\"{D5_HEALTH_TOKEN}\"}}");
            let _ = write_json_response(&mut writer, 200, "OK", &body);
        }
        ("POST", "/echo") => {
            let hdr_ok = req
                .headers
                .get("x-starry-l4")
                .is_some_and(|v| v.trim() == "ok");
            let body_str = String::from_utf8_lossy(&req.body).into_owned();
            let body_ok = body_str == D5_POST_PAYLOAD;
            {
                let mut st = stats.lock().expect("stats");
                st.post_hits += 1;
                st.post_header_ok = st.post_header_ok || hdr_ok;
                st.post_body_ok = st.post_body_ok || body_ok;
            }
            if hdr_ok && body_ok {
                let resp = format!("ECHO:{body_str}");
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = writer.write_all(raw.as_bytes());
                let _ = writer.flush();
            } else {
                let _ = write_json_response(
                    &mut writer,
                    400,
                    "Bad Request",
                    "{\"error\":\"mismatch\"}",
                );
            }
        }
        _ => {
            let _ = write_json_response(&mut writer, 404, "Not Found", "{\"error\":\"not_found\"}");
        }
    }
}

fn handle_d5_net(req: &MockRequest, target_port: u16) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Bash"]) {
        return err;
    }

    if let Some(res) = find_result(&req.tool_results, D5_POST_ID) {
        if res.is_error {
            return bad_req(format!("curl POST error: {}", res.content));
        }
        let expected_echo = format!("ECHO:{D5_POST_PAYLOAD}");
        if !res.content.contains(&expected_echo) {
            return bad_req(format!(
                "curl POST missing '{expected_echo}': {:?}",
                res.content
            ));
        }
        return MockResponse::Text(D5_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D5_GET_ID) {
        if res.is_error {
            return bad_req(format!("curl GET error: {}", res.content));
        }
        if !res.content.contains(D5_HEALTH_TOKEN) {
            return bad_req(format!(
                "curl GET missing '{D5_HEALTH_TOKEN}': {:?}",
                res.content
            ));
        }
        let cmd = format!(
            "curl -fsS --noproxy '*' -X POST -H 'X-Starry-L4: ok' --data '{D5_POST_PAYLOAD}' http://127.0.0.1:{target_port}/echo"
        );
        return MockResponse::ToolUse(ToolCall {
            id: D5_POST_ID.to_string(),
            name: "Bash".to_string(),
            input: Value::obj([("command", Value::String(cmd))]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D5 tool_results: {:?}",
            req.tool_results
        ));
    }

    let cmd = format!("curl -fsS --noproxy '*' http://127.0.0.1:{target_port}/health");
    MockResponse::ToolUse(ToolCall {
        id: D5_GET_ID.to_string(),
        name: "Bash".to_string(),
        input: Value::obj([("command", Value::String(cmd))]),
    })
}

fn run_d5_net(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d5_net")), "claude-l4-d5")?;
        let target = LoopbackHttpTarget::start()?;
        let port = target.port();
        let prompt = format!(
            "Query GET http://127.0.0.1:{port}/health and POST http://127.0.0.1:{port}/echo with \
             curl."
        );
        let stats = run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D5_DONE,
            (3, 3, 3, 2, 2, 0),
            move |req| handle_d5_net(req, port),
        )?;
        let http_st = target.shutdown()?;
        if http_st
            != (HttpTargetStats {
                get_hits: 1,
                post_hits: 1,
                post_header_ok: true,
                post_body_ok: true,
            })
        {
            return Err(format!("loopback HTTP target stats mismatch: {http_st:?}"));
        }
        Ok(stats)
    })();
    to_dim_result(
        "D5_NET",
        "loopback_http_curl",
        t0.elapsed(),
        res,
        "GET /health + POST /echo verified",
    )
}

// ============================================================================
// D6_TUI: Real PTY TUI Display & Multi-Turn Interaction (reuses Level 3)
// ============================================================================

fn run_d6_tui(parent: &Path, claude_bin: &str) -> DimResult {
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

fn to_dim_result(
    id: &'static str,
    name: &'static str,
    elapsed: Duration,
    res: Result<MockStats, String>,
    ok_detail: &str,
) -> DimResult {
    match res {
        Ok(s) => DimResult {
            id,
            name,
            passed: true,
            elapsed_ms: elapsed.as_millis(),
            requests: s.total_requests,
            tool_calls: s.tool_calls_emitted,
            tool_results: s.tool_results_received,
            tool_errors: s.tool_errors_received,
            detail: ok_detail.to_string(),
        },
        Err(err) => DimResult {
            id,
            name,
            passed: false,
            elapsed_ms: elapsed.as_millis(),
            requests: 0,
            tool_calls: 0,
            tool_results: 0,
            tool_errors: 0,
            detail: one_line(&err),
        },
    }
}

fn one_line(s: &str) -> String {
    let collapsed: String = s
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '|' => ' ',
            other => other,
        })
        .collect();
    if collapsed.len() > 240 {
        let mut end = 240;
        while end > 0 && !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &collapsed[..end])
    } else {
        collapsed
    }
}

/// Runs all 6 Level 4 dimensions sequentially, prints the structured comparison matrix,
/// and returns `Ok(())` iff all 6 dimensions pass.
pub fn run_l4(workdir_override: Option<PathBuf>, claude_bin: &str) -> Result<(), String> {
    let suite_t0 = Instant::now();
    let suite_guard = WorkdirGuard::create(workdir_override, "claude-l4")?;
    let parent = suite_guard.work_dir();
    println!("L4 workdir: {}", suite_guard.root().display());

    let results = vec![
        run_d1_fs(&parent, claude_bin),
        run_d2_shell(&parent, claude_bin),
        run_d3_search(&parent, claude_bin),
        run_d4_git(&parent, claude_bin),
        run_d5_net(&parent, claude_bin),
        run_d6_tui(&parent, claude_bin),
    ];

    println!("L4_MATRIX_HEADER: dim|name|status|elapsed_ms|reqs|tools|results|errors|detail");
    let mut passed = 0usize;
    let mut failed_ids = Vec::new();
    for r in &results {
        let status = if r.passed {
            passed += 1;
            "PASS"
        } else {
            failed_ids.push(r.id);
            "FAIL"
        };
        println!(
            "L4_MATRIX_ROW: {}|{}|{}|{}|{}|{}|{}|{}|{}",
            r.id,
            r.name,
            status,
            r.elapsed_ms,
            r.requests,
            r.tool_calls,
            r.tool_results,
            r.tool_errors,
            r.detail
        );
    }
    let total = results.len();
    let failed = total - passed;
    println!(
        "L4_SUMMARY: passed={passed}/{total} failed={failed} elapsed_ms={}",
        suite_t0.elapsed().as_millis()
    );

    if failed > 0 {
        return Err(format!("Level 4 suite failed dimensions: {failed_ids:?}"));
    }
    println!("STARRY_CLAUDE_CODE_L4_PASSED");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, io::Read};

    use super::*;

    fn req_with(tools: &[&str], results: Vec<ToolResult>) -> MockRequest {
        MockRequest {
            method: "POST".to_string(),
            path: "/v1/messages".to_string(),
            headers: BTreeMap::from([
                ("content-type".to_string(), "application/json".to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ]),
            body_json: Value::obj([("messages", Value::Array(Vec::new()))]),
            model: "claude-sonnet".to_string(),
            stream: true,
            tools: tools.iter().map(|s| s.to_string()).collect(),
            tool_results: results,
        }
    }

    #[test]
    fn d1_fs_handler_drives_write_read_edit_read_and_rejects_error() {
        let p = Path::new("/tmp/notes.txt");
        let tools = ["Write", "Read", "Edit"];

        assert!(matches!(
            handle_d1_fs(&req_with(&tools, vec![]), p),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Write"
        ));
        assert!(matches!(
            handle_d1_fs(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D1_WRITE_ID.into(),
                        content: "ok".into(),
                        is_error: false
                    }]
                ),
                p
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Read"
        ));
        assert!(matches!(
            handle_d1_fs(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D1_READ1_ID.into(),
                        content: D1_INIT_CONTENT.into(),
                        is_error: false
                    }]
                ),
                p
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Edit"
        ));
        assert!(matches!(
            handle_d1_fs(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D1_EDIT_ID.into(),
                        content: "edited".into(),
                        is_error: false
                    }]
                ),
                p
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Read"
        ));
        assert!(matches!(
            handle_d1_fs(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D1_READ2_ID.into(),
                        content: D1_FINAL_CONTENT.into(),
                        is_error: false
                    }]
                ),
                p
            ),
            MockResponse::Text(t) if t == D1_DONE
        ));
        assert!(matches!(
            handle_d1_fs(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D1_EDIT_ID.into(),
                        content: "failed".into(),
                        is_error: true
                    }]
                ),
                p
            ),
            MockResponse::JsonError { status: 400, .. }
        ));
    }

    #[test]
    fn d3_search_handler_validates_glob_grep_and_rg() {
        let w = Path::new("/tmp/work");
        let tools = ["Glob", "Grep", "Bash"];
        assert!(matches!(
            handle_d3_search(&req_with(&tools, vec![]), w),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Glob"
        ));
        assert!(matches!(
            handle_d3_search(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D3_GLOB_ID.into(),
                        content: "src/alpha.c\nsrc/beta.c\ndocs/readme.md".into(),
                        is_error: false
                    }]
                ),
                w
            ),
            MockResponse::JsonError { status: 400, .. }
        ));
        assert!(matches!(
            handle_d3_search(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D3_GLOB_ID.into(),
                        content: "src/alpha.c\nsrc/beta.c".into(),
                        is_error: false
                    }]
                ),
                w
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Grep"
        ));
        assert!(matches!(
            handle_d3_search(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D3_GREP_ID.into(),
                        content: format!("src/beta.c:2:{D3_NEEDLE}"),
                        is_error: false
                    }]
                ),
                w
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Bash"
        ));
        assert!(matches!(
            handle_d3_search(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D3_RG_ID.into(),
                        content: format!("beta.c:2:const char *TAG = \"{D3_NEEDLE}\";"),
                        is_error: false
                    }]
                ),
                w
            ),
            MockResponse::Text(t) if t == D3_DONE
        ));
    }

    #[test]
    fn d5_loopback_http_target_serves_health_and_echo_and_tracks_hits() {
        let srv = LoopbackHttpTarget::start().expect("start target");
        let port = srv.port();

        let mut c1 = TcpStream::connect(("127.0.0.1", port)).expect("connect GET");
        c1.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .expect("send GET");
        let mut r1 = String::new();
        c1.read_to_string(&mut r1).expect("read GET");
        assert!(
            r1.contains("200 OK") && r1.contains(D5_HEALTH_TOKEN),
            "{r1}"
        );

        let mut c2 = TcpStream::connect(("127.0.0.1", port)).expect("connect POST");
        let post = format!(
            "POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Starry-L4: ok\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{D5_POST_PAYLOAD}",
            D5_POST_PAYLOAD.len()
        );
        c2.write_all(post.as_bytes()).expect("send POST");
        let mut r2 = String::new();
        c2.read_to_string(&mut r2).expect("read POST");
        assert!(
            r2.contains("200 OK") && r2.contains(&format!("ECHO:{D5_POST_PAYLOAD}")),
            "{r2}"
        );

        let st = srv.shutdown().expect("shutdown target");
        assert_eq!(
            st,
            HttpTargetStats {
                get_hits: 1,
                post_hits: 1,
                post_header_ok: true,
                post_body_ok: true,
            }
        );
    }

    #[test]
    fn d4_git_handler_drives_full_git_lifecycle() {
        let w = Path::new("/tmp/repo");
        let f = Path::new("/tmp/repo/repo.txt");
        let tools = ["Write", "Read", "Edit", "Bash"];
        assert!(matches!(
            handle_d4_git(&req_with(&tools, vec![]), w, f),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Write"
        ));
        assert!(matches!(
            handle_d4_git(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D4_WRITE_ID.into(),
                        content: "ok".into(),
                        is_error: false
                    }]
                ),
                w,
                f
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Bash"
        ));
        assert!(matches!(
            handle_d4_git(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D4_GIT_INIT_ID.into(),
                        content: "committed".into(),
                        is_error: false
                    }]
                ),
                w,
                f
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Read"
        ));
        assert!(matches!(
            handle_d4_git(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D4_READ_ID.into(),
                        content: "version=1\n".into(),
                        is_error: false
                    }]
                ),
                w,
                f
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Edit"
        ));
        assert!(matches!(
            handle_d4_git(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D4_EDIT_ID.into(),
                        content: "edited".into(),
                        is_error: false
                    }]
                ),
                w,
                f
            ),
            MockResponse::ToolUse(ToolCall { name, .. }) if name == "Bash"
        ));
        assert!(matches!(
            handle_d4_git(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D4_GIT_FINISH_ID.into(),
                        content: "-version=1\n+version=2\nfeat: v2\ninit: v1\nCLEAN_OK\n".into(),
                        is_error: false
                    }]
                ),
                w,
                f
            ),
            MockResponse::Text(t) if t == D4_DONE
        ));
    }

    #[test]
    fn d5_net_handler_drives_get_and_post_and_rejects_mismatch() {
        let tools = ["Bash"];
        assert!(matches!(
            handle_d5_net(&req_with(&tools, vec![]), 18080),
            MockResponse::ToolUse(ToolCall { id, .. }) if id == D5_GET_ID
        ));
        assert!(matches!(
            handle_d5_net(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D5_GET_ID.into(),
                        content: format!("{{\"token\":\"{D5_HEALTH_TOKEN}\"}}"),
                        is_error: false
                    }]
                ),
                18080
            ),
            MockResponse::ToolUse(ToolCall { id, .. }) if id == D5_POST_ID
        ));
        assert!(matches!(
            handle_d5_net(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D5_POST_ID.into(),
                        content: format!("ECHO:{D5_POST_PAYLOAD}"),
                        is_error: false
                    }]
                ),
                18080
            ),
            MockResponse::Text(t) if t == D5_DONE
        ));
        assert!(matches!(
            handle_d5_net(
                &req_with(
                    &tools,
                    vec![ToolResult {
                        tool_use_id: D5_POST_ID.into(),
                        content: "wrong body".into(),
                        is_error: false
                    }]
                ),
                18080
            ),
            MockResponse::JsonError { status: 400, .. }
        ));
    }

    #[test]
    fn one_line_sanitizes_pipes_newlines_and_truncates_utf8_safely() {
        assert_eq!(one_line("a|b\nc\rd"), "a b c d");
        let long_utf8 = "─".repeat(120);
        let clipped = one_line(&long_utf8);
        assert!(clipped.ends_with("..."));
        assert!(clipped.len() <= 243);
    }
}
