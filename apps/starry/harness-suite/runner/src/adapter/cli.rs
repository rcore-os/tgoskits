//! Generic CLI adapter driver.
//!
//! An adapter manifest is data: a launch command with placeholders, optional
//! environment, and optional config templates. This module materialises the
//! isolated workdir/home, writes config files, spawns the harness in its own
//! process group, and gives the engine a bounded wait with tree cleanup.

use std::{
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::adapter::manifest::AgentManifest;

/// Fixed API key the offline mock accepts. Deliberately not a secret.
pub const MOCK_API_KEY: &str = "harness-suite-mock-key";

/// How often `wait_timeout` polls `try_wait`.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long `finish` waits for the drain threads before detaching them.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// How often `finish` checks whether the drain threads reached EOF.
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Per-stream capture cap; extra bytes are read and discarded so a chatty
/// harness cannot exhaust runner memory or block on a full pipe.
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const WNOHANG: i32 = 1;
#[cfg(unix)]
const PR_SET_CHILD_SUBREAPER: i32 = 36;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn prctl(option: i32, ...) -> i32;
}

/// A prepared adapter bound to one isolated workspace.
#[derive(Debug, Clone)]
pub struct Adapter {
    manifest: AgentManifest,
    adapter_dir: PathBuf,
    suite_bin_dir: PathBuf,
    workdir: PathBuf,
    home: PathBuf,
    mock_url: String,
}

impl Adapter {
    /// Bind a manifest to the directories and mock URL used for one run.
    ///
    /// `adapter_dir` must be the directory that contains the adapter manifest
    /// (`adapters/<id>/`): `config_files[].template` paths are resolved
    /// relative to it, per [`crate::adapter::manifest::ConfigFile`].
    pub fn new(
        manifest: AgentManifest,
        adapter_dir: impl Into<PathBuf>,
        suite_bin_dir: impl Into<PathBuf>,
        workdir: impl Into<PathBuf>,
        home: impl Into<PathBuf>,
        mock_url: impl Into<String>,
    ) -> Self {
        Self {
            manifest,
            adapter_dir: adapter_dir.into(),
            suite_bin_dir: suite_bin_dir.into(),
            workdir: workdir.into(),
            home: home.into(),
            mock_url: mock_url.into(),
        }
    }

    /// Create the isolated workdir/home and materialise declared config files.
    ///
    /// Placeholders in both the destination path and the template contents are
    /// substituted; the template path itself is relative to the adapter dir.
    /// A relative destination is resolved against the isolated workdir, never
    /// the runner's cwd. Config templates receive an empty `{prompt}`.
    pub fn prepare(&self) -> Result<(), String> {
        create_dir(&self.workdir, "workdir")?;
        create_dir(&self.home, "home")?;

        for config in &self.manifest.config_files {
            let template_path = self.adapter_dir.join(&config.template);
            let template = fs::read_to_string(&template_path).map_err(|err| {
                format!("read config template {}: {err}", template_path.display())
            })?;

            let destination = PathBuf::from(self.substitute(&config.path, "")?);
            let destination = if destination.is_absolute() {
                destination
            } else {
                self.workdir.join(destination)
            };
            if let Some(parent) = destination.parent() {
                if !parent.as_os_str().is_empty() {
                    create_dir(parent, "config directory")?;
                }
            }
            fs::write(&destination, self.substitute(&template, "")?)
                .map_err(|err| format!("write config {}: {err}", destination.display()))?;
        }
        Ok(())
    }

    /// Spawn the harness for `prompt` with the workdir as cwd and `HOME` set to
    /// the isolated home. Stdout/stderr are drained and captured by threads.
    pub fn launch(&self, prompt: &str) -> Result<AgentProcess, String> {
        let argv: Vec<String> = self
            .manifest
            .launch
            .cmd
            .iter()
            .map(|argument| self.substitute(argument, prompt))
            .collect::<Result<Vec<String>, String>>()?;
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| format!("adapter `{}` has an empty launch command", self.manifest.id))?;

        let mut command = Command::new(program);
        // The suite runs offline against the loopback mock only: clear the
        // inherited environment so real credentials and proxies can never
        // reach the harness, then restore the minimal allowlist its tools
        // need (PATH for sh/gcc/git, the isolated HOME, and an explicit
        // no-proxy for the loopback mock) before applying manifest env.
        command
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
            )
            .env("HOME", &self.home)
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .args(arguments)
            .current_dir(&self.workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &self.manifest.launch.env {
            command.env(key, self.substitute(value, prompt)?);
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group so kill_tree can reap grandchildren...
            command.process_group(0);
            // ...and become a child subreaper so `setsid()` descendants that
            // orphan themselves are adopted here instead of escaping to init
            // (house pattern: apps/starry/codex-cli/tests/supervise.py).
            // Safety: prctl is the libc syscall; the flag is process-wide.
            if unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1usize) } != 0 {
                return Err("prctl(PR_SET_CHILD_SUBREAPER) failed".to_string());
            }
        }

        let mut child = command
            .spawn()
            .map_err(|err| format!("spawn {program}: {err}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "child stdout was not piped".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "child stderr was not piped".to_string())?;
        let (stdout_buffer, stdout_thread) = spawn_drain(stdout);
        let (stderr_buffer, stderr_thread) = spawn_drain(stderr);

        Ok(AgentProcess {
            child,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            stdout_buffer,
            stderr_buffer,
            reaped: false,
            status: None,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    /// Builds the interactive TUI launch command from `ui.cmd` with the same
    /// isolated environment as [`Adapter::launch`]. The caller wires stdio to
    /// a PTY (see [`crate::adapter::pty::PtySession::spawn`]); nothing is
    /// spawned here.
    pub fn tui_command(&self) -> Result<std::process::Command, String> {
        let argv: Vec<String> = self
            .manifest
            .ui
            .cmd
            .iter()
            .map(|argument| self.substitute(argument, ""))
            .collect::<Result<Vec<String>, String>>()?;
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| format!("adapter `{}` has an empty ui.cmd", self.manifest.id))?;

        let mut command = std::process::Command::new(program);
        // Same offline sandbox as the exec launch: no inherited credentials or
        // proxies may reach the harness.
        command
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
            )
            .env("HOME", &self.home)
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .args(arguments)
            .current_dir(&self.workdir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for (key, value) in &self.manifest.launch.env {
            command.env(key, self.substitute(value, "")?);
        }
        Ok(command)
    }

    /// Replace manifest placeholders in one string. `prompt` is empty while
    /// config templates are materialised by [`Adapter::prepare`].
    fn substitute(&self, text: &str, prompt: &str) -> Result<String, String> {
        let mut out = text
            .replace("{prompt}", prompt)
            .replace("{mock_url}", &self.mock_url)
            .replace("{mock_key}", MOCK_API_KEY)
            .replace("{suite_bin_dir}", &self.suite_bin_dir.to_string_lossy())
            .replace("{workdir}", &self.workdir.to_string_lossy())
            .replace("{home}", &self.home.to_string_lossy());
        // `{cli_dir}` resolves through HARNESS_CLI_DIR. Only manifests that
        // reference it require the variable, and requiring it must fail
        // loudly: a silent host-specific default only breaks at spawn, long
        // after where the fix belongs.
        if out.contains("{cli_dir}") {
            out = out.replace("{cli_dir}", &cli_dir()?);
        }
        Ok(out)
    }
}

/// Directory holding the real harness CLIs, supplied by `HARNESS_CLI_DIR` so
/// manifests stay machine-independent (`{cli_dir}/claude` instead of host
/// paths). There is no silent fallback: an unset variable must be reported as
/// such, not papered over with one machine's layout.
fn cli_dir() -> Result<String, String> {
    std::env::var("HARNESS_CLI_DIR").map_err(|_| {
        "HARNESS_CLI_DIR is not set; point it at the directory containing the harness CLIs".into()
    })
}

fn create_dir(path: &Path, what: &str) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|err| format!("create {what} {}: {err}", path.display()))
}

/// Spawn a thread that drains `stream` into a shared, capped buffer.
///
/// The buffer is shared with the [`AgentProcess`] so output captured before a
/// drain deadline is still visible if the thread is detached.
fn spawn_drain(mut stream: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buffer);
    let handle = thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut sink = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    let remaining = MAX_CAPTURE_BYTES.saturating_sub(sink.len());
                    if remaining > 0 {
                        sink.extend_from_slice(&chunk[..n.min(remaining)]);
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    (buffer, handle)
}

fn take_output(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = buffer.lock().unwrap_or_else(PoisonError::into_inner);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Kill and reap adopted descendants (see `PR_SET_CHILD_SUBREAPER`).
///
/// SIGTERM with a 5 s grace first, then SIGKILL with 2 s, mirroring
/// `apps/starry/codex-cli/tests/supervise.py`. A descendant that survives
/// both is an explicit error; zombies count as collected (they hold no
/// pipes).
#[cfg(unix)]
fn reap_adopted_descendants() -> Result<(), String> {
    let mut remaining = surviving_descendants();
    if remaining.is_empty() {
        return Ok(());
    }
    for pid in &remaining {
        unsafe { kill(*pid, SIGTERM) };
    }
    let mut deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        reap_pids(&remaining);
        remaining = surviving_descendants();
        if remaining.is_empty() {
            return Ok(());
        }
        thread::sleep(DRAIN_POLL_INTERVAL);
    }
    for pid in &remaining {
        unsafe { kill(*pid, SIGKILL) };
    }
    deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        reap_pids(&remaining);
        remaining = surviving_descendants();
        if remaining.is_empty() {
            return Ok(());
        }
        thread::sleep(DRAIN_POLL_INTERVAL);
    }
    Err(format!("descendants survived cleanup: {remaining:?}"))
}

/// Collect specific pids only. `waitpid(-1)` is process-wide here and would
/// steal children other threads are still waiting on (observed: parallel
/// dimension runs lost their harness to another test's cleanup).
#[cfg(unix)]
fn reap_pids(pids: &[i32]) {
    for pid in pids {
        unsafe { waitpid(*pid, std::ptr::null_mut(), WNOHANG) };
    }
}

#[cfg(not(unix))]
fn reap_adopted_descendants() -> Result<(), String> {
    Ok(())
}

/// Live descendants that cleanup owns: the calling thread's own children
/// plus the main thread's. `PR_SET_CHILD_SUBREAPER` reparents orphans to the
/// thread-group leader (verified: a `setsid()` grandchild adopted from a
/// worker thread lands in `/proc/<pid>/children` of the main thread), so
/// `launch`/`finish` on one thread must consult both lists. Sibling worker
/// threads' children are deliberately excluded — one agent's cleanup must
/// never kill another agent's live harness (tests serialise launches for
/// the same reason; production runs one agent per process).
#[cfg(unix)]
fn surviving_descendants() -> Vec<i32> {
    let mut pids = Vec::new();
    let leader = std::process::id();
    // The `children` file exists only under `task/<tid>/`; the main thread's
    // tid equals the tgid, so its list lives at `/proc/<pid>/task/<pid>/`.
    for path in [
        "/proc/thread-self/children".to_string(),
        format!("/proc/{leader}/task/{leader}/children"),
    ] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for field in text.split_whitespace() {
            if let Ok(pid) = field.parse::<i32>() {
                if process_running(pid) {
                    pids.push(pid);
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(unix)]
fn process_running(pid: i32) -> bool {
    if unsafe { kill(pid, 0) } != 0 {
        return false;
    }
    // A zombie holds no pipes; treat it as collected so a child owned by
    // another thread cannot fail the cleanup.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.chars().nth(1))
                != Some('Z')
        })
        .unwrap_or(false)
}

/// A spawned harness process with captured output.
pub struct AgentProcess {
    child: Child,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stdout_buffer: Arc<Mutex<Vec<u8>>>,
    stderr_buffer: Arc<Mutex<Vec<u8>>>,
    /// Whether the child has been reaped and its status recorded.
    reaped: bool,
    status: Option<ExitStatus>,
    /// Captured stdout; filled in by [`AgentProcess::wait_timeout`] or
    /// [`AgentProcess::kill_tree`].
    pub stdout: String,
    /// Captured stderr; filled in by [`AgentProcess::wait_timeout`] or
    /// [`AgentProcess::kill_tree`].
    pub stderr: String,
}

impl AgentProcess {
    /// Wait up to `timeout`, polling every 20 ms.
    ///
    /// On success the child is reaped and its output is published; afterwards
    /// [`AgentProcess::kill_tree`] is a no-op returning the cached status. On
    /// timeout (or if `try_wait` fails) the whole process group is killed
    /// before an error is returned, so no child is leaked. Output draining is
    /// bounded so a surviving grandchild holding the pipes cannot hang this
    /// call past the deadline; incomplete descendant cleanup is reported as
    /// an error instead of being detached.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return self.finish(status),
                Ok(None) => {}
                Err(err) => {
                    let cleanup = self.kill_tree().err();
                    return Err(match cleanup {
                        Some(cleanup) => format!("wait for agent: {err}; cleanup: {cleanup}"),
                        None => format!("wait for agent: {err}"),
                    });
                }
            }
            if Instant::now() >= deadline {
                let cleanup = self.kill_tree().err();
                return Err(match cleanup {
                    Some(cleanup) => {
                        format!("agent did not exit within {timeout:?}; cleanup: {cleanup}")
                    }
                    None => format!("agent did not exit within {timeout:?}"),
                });
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Kill the process group (falling back to the direct child) and collect
    /// the exit status and remaining output.
    ///
    /// Invariant: only call this while the child is still running. Once
    /// [`AgentProcess::wait_timeout`] has reaped the child this method is a
    /// no-op returning the cached status: signalling a reaped pid could hit an
    /// unrelated process group if the kernel has reused it.
    pub fn kill_tree(&mut self) -> Result<ExitStatus, String> {
        if let Some(status) = self.status {
            return Ok(status);
        }

        #[cfg(unix)]
        {
            let pid = self.child.id() as i32;
            // Safety: `kill` is the libc syscall; a negative pid targets the
            // process group created by `process_group(0)` at spawn time.
            let group_killed = unsafe { kill(-pid, SIGKILL) } == 0;
            let child_killed = group_killed || unsafe { kill(pid, SIGKILL) } == 0;
            if !child_killed {
                let _ = self.child.kill();
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }

        let status = self
            .child
            .wait()
            .map_err(|err| format!("wait for agent: {err}"))?;
        self.finish(status)
    }

    /// Record the status, reclaim adopted descendants, then wait up to
    /// [`DRAIN_TIMEOUT`] for the drain threads to hit EOF. An incomplete
    /// cleanup is an explicit error: the output captured so far is published,
    /// but a drain thread still blocked at the deadline means a descendant
    /// survived with an inherited pipe, and that must not be silently
    /// detached into the next dimension.
    fn finish(&mut self, status: ExitStatus) -> Result<ExitStatus, String> {
        self.reaped = true;
        self.status = Some(status);

        // Kill-and-reap whatever the subreaper adopted (`setsid()` escapees
        // and orphaned grandchildren): their exit closes the inherited pipes
        // so the drain threads can reach EOF.
        let cleanup = reap_adopted_descendants();

        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while !self.drains_finished() && Instant::now() < deadline {
            thread::sleep(DRAIN_POLL_INTERVAL);
        }
        let drains_stalled = !self.drains_finished();
        for handle in [self.stdout_thread.take(), self.stderr_thread.take()]
            .into_iter()
            .flatten()
        {
            if handle.is_finished() {
                let _ = handle.join();
            }
            // Not finished: the thread keeps running; the caller is told the
            // cleanup was incomplete instead of the stall being hidden.
        }

        self.stdout = take_output(&self.stdout_buffer);
        self.stderr = take_output(&self.stderr_buffer);
        cleanup?;
        if drains_stalled {
            return Err(format!(
                "drain threads did not reach EOF within {DRAIN_TIMEOUT:?}: descendant cleanup \
                 left a pipe open"
            ));
        }
        Ok(status)
    }

    fn drains_finished(&self) -> bool {
        let stdout_done = match &self.stdout_thread {
            Some(handle) => handle.is_finished(),
            None => true,
        };
        let stderr_done = match &self.stderr_thread {
            Some(handle) => handle.is_finished(),
            None => true,
        };
        stdout_done && stderr_done
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::{adapter::manifest::AgentManifest, mock::json::Json};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    /// Serialises tests that spawn processes: adopted orphans share the main
    /// thread's children list across parallel tests, so one test's cleanup
    /// would otherwise race another test's harness.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "harness-suite-cli-{name}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("create temp root");
        root
    }

    fn parse_echoed_pid(stdout: &str) -> i32 {
        stdout
            .split_whitespace()
            .find_map(|token| token.strip_prefix("pid="))
            .expect("fixture must echo pid=")
            .parse()
            .expect("numeric pid")
    }

    /// Cleanup success means no live process holding pipes; a zombie has
    /// already released its file descriptors and counts as collected.
    fn process_alive(pid: i32) -> bool {
        process_running(pid)
    }

    fn test_adapter(root: &Path, command: &[&str]) -> Adapter {
        let cmd = Json::Arr(
            command
                .iter()
                .map(|argument| Json::Str((*argument).to_string()))
                .collect(),
        );
        let manifest = Json::Obj(vec![
            ("id".into(), Json::Str("test".into())),
            ("protocol".into(), Json::Str("anthropic".into())),
            (
                "launch".into(),
                Json::Obj(vec![
                    ("mode".into(), Json::Str("exec".into())),
                    ("cmd".into(), cmd),
                ]),
            ),
        ]);
        Adapter::new(
            AgentManifest::parse(&manifest).expect("manifest"),
            root.to_path_buf(),
            root.to_path_buf(),
            root.join("work"),
            root.join("home"),
            "http://127.0.0.1:1",
        )
    }

    #[test]
    fn prepare_materialises_config_templates_with_placeholders() {
        let root = temp_root("config");
        let adapter_dir = root.join("adapter");
        fs::create_dir_all(&adapter_dir).expect("create adapter dir");
        let template = [
            "url={mock_url}",
            "key={mock_key}",
            "home={home}",
            "work={workdir}",
            "bin={suite_bin_dir}",
            "prompt={prompt}",
            "",
        ]
        .join("\n");
        fs::write(adapter_dir.join("config.tmpl"), template).expect("write template");

        let manifest = AgentManifest::parse(
            &Json::parse(
                r#"{
                    "id": "test",
                    "protocol": "anthropic",
                    "config_files": [
                        {"path": "{home}/nested/config.json", "template": "config.tmpl"},
                        {"path": "relative/config.json", "template": "config.tmpl"}
                    ]
                }"#,
            )
            .expect("manifest json"),
        )
        .expect("manifest");

        let workdir = root.join("work");
        let home = root.join("home");
        let suite_bin_dir = root.join("bin");
        let adapter = Adapter::new(
            manifest,
            adapter_dir,
            suite_bin_dir.clone(),
            workdir.clone(),
            home.clone(),
            "http://127.0.0.1:1",
        );
        adapter.prepare().expect("prepare");

        assert!(workdir.is_dir());
        assert!(home.is_dir());
        let expected = format!(
            "url=http://127.0.0.1:1\nkey={MOCK_API_KEY}\nhome={}\nwork={}\nbin={}\nprompt=\n",
            home.display(),
            workdir.display(),
            suite_bin_dir.display()
        );
        let absolute =
            fs::read_to_string(home.join("nested/config.json")).expect("absolute config");
        assert_eq!(absolute, expected);
        // Relative destinations are anchored at the isolated workdir.
        let relative =
            fs::read_to_string(workdir.join("relative/config.json")).expect("relative config");
        assert_eq!(relative, expected);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn kill_tree_after_successful_wait_is_a_noop() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = temp_root("noop");
        let adapter = test_adapter(&root, &["/bin/sh", "-c", "exit 3"]);
        adapter.prepare().expect("prepare");
        let mut process = adapter.launch("").expect("launch");

        let status = process.wait_timeout(Duration::from_secs(5)).expect("exit");
        assert_eq!(status.code(), Some(3));
        assert!(process.reaped);
        assert_eq!(process.status.and_then(|status| status.code()), Some(3));

        let started = Instant::now();
        let cached = process.kill_tree().expect("no-op after reap");
        assert_eq!(cached.code(), Some(3));
        assert!(started.elapsed() < Duration::from_secs(1));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wait_timeout_reaps_orphans_holding_pipes() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = temp_root("drain");
        let adapter = test_adapter(&root, &["/bin/sh", "-c", "sleep 300 & echo pid=$!"]);
        adapter.prepare().expect("prepare");
        let mut process = adapter.launch("").expect("launch");

        let started = Instant::now();
        let status = process.wait_timeout(Duration::from_secs(10)).expect("exit");
        let elapsed = started.elapsed();
        assert!(status.success(), "{status}");
        let pid = parse_echoed_pid(&process.stdout);
        assert!(
            !process_alive(pid),
            "orphan grandchild {pid} holding the pipes must be reaped"
        );
        assert!(
            elapsed < DRAIN_TIMEOUT,
            "drains should end as soon as the orphan is reaped: {elapsed:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn kill_tree_reaps_setsid_descendants() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = temp_root("reap");
        let adapter = test_adapter(
            &root,
            &["/bin/sh", "-c", "setsid sleep 300 & echo pid=$!; sleep 300"],
        );
        adapter.prepare().expect("prepare");
        let mut process = adapter.launch("").expect("launch");

        let error = process
            .wait_timeout(Duration::from_millis(500))
            .expect_err("timeout expected");
        assert!(error.contains("did not exit"), "{error}");
        let pid = parse_echoed_pid(&process.stdout);
        assert!(
            !process_alive(pid),
            "setsid descendant {pid} must be reaped with the tree"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn finish_reports_error_when_drain_threads_stall() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // White-box: a drain thread that never reaches EOF must surface as an
        // explicit error instead of being silently detached.
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 300")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stderr = child.stderr.take().expect("stderr");
        let (stderr_buffer, stderr_thread) = spawn_drain(stderr);
        let stalled = thread::spawn(|| thread::sleep(Duration::from_secs(3600)));
        let mut process = AgentProcess {
            child,
            stdout_thread: Some(stalled),
            stderr_thread: Some(stderr_thread),
            stdout_buffer: Arc::new(Mutex::new(Vec::new())),
            stderr_buffer,
            reaped: false,
            status: None,
            stdout: String::new(),
            stderr: String::new(),
        };

        let error = process.kill_tree().expect_err("stalled drain must error");
        assert!(error.contains("drain"), "{error}");
    }

    #[test]
    fn captured_output_is_capped() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = temp_root("cap");
        let adapter = test_adapter(
            &root,
            &[
                "/bin/sh",
                "-c",
                "i=0; while [ $i -lt 2048 ]; do printf '%1024s' ' '; i=$((i+1)); done",
            ],
        );
        adapter.prepare().expect("prepare");
        let mut process = adapter.launch("").expect("launch");

        let status = process.wait_timeout(Duration::from_secs(10)).expect("exit");
        assert!(status.success(), "{status}");
        assert_eq!(process.stdout.len(), MAX_CAPTURE_BYTES);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launch_clears_host_environment_and_keeps_allowlist() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let root = temp_root("env");
        // Sensitive host variables must never reach the harness: the suite runs
        // offline against the loopback mock and must not pick up real
        // credentials or proxies from the parent environment.
        std::env::set_var("ANTHROPIC_API_KEY", "sk-parent-secret");
        std::env::set_var("HTTP_PROXY", "http://bad-proxy:1");
        let cmd = Json::Arr(
            [
                "/bin/sh",
                "-c",
                r#"printf 'key=%s proxy=%s suite=%s path=%s home=%s' "${ANTHROPIC_API_KEY:-none}" "${HTTP_PROXY:-none}" "${SUITE_TEST_VAR:-none}" "$([ -n "${PATH:-}" ] && echo yes || echo no)" "$([ -n "${HOME:-}" ] && echo yes || echo no)""#,
            ]
            .iter()
            .map(|argument| Json::Str((*argument).to_string()))
            .collect(),
        );
        let manifest = Json::Obj(vec![
            ("id".into(), Json::Str("test".into())),
            ("protocol".into(), Json::Str("anthropic".into())),
            (
                "launch".into(),
                Json::Obj(vec![
                    ("mode".into(), Json::Str("exec".into())),
                    ("cmd".into(), cmd),
                    (
                        "env".into(),
                        Json::Obj(vec![(
                            "SUITE_TEST_VAR".into(),
                            Json::Str("from-manifest".into()),
                        )]),
                    ),
                ]),
            ),
        ]);
        let adapter = Adapter::new(
            AgentManifest::parse(&manifest).expect("manifest"),
            root.to_path_buf(),
            root.to_path_buf(),
            root.join("work"),
            root.join("home"),
            "http://127.0.0.1:1",
        );
        adapter.prepare().expect("prepare");
        let mut process = adapter.launch("").expect("launch");
        let status = process.wait_timeout(Duration::from_secs(5)).expect("exit");
        assert!(status.success(), "{status}");
        assert_eq!(
            process.stdout,
            "key=none proxy=none suite=from-manifest path=yes home=yes"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
