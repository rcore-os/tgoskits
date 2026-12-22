//! Level 2 non-interactive single-task scenario:
//! `qodercli -p` -> mock model API -> `Write hello.c` -> `Bash gcc/run` -> final text.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::mock::{
    EXPECTED_HELLO_C, EXPECTED_HELLO_OK, EXPECTED_TASK_DONE, MODEL_KEY, MockServer, MockStats,
    PERSONAL_TOKEN,
};

const PROMPT: &str = "Write a C program hello.c in the current directory that prints \
                      QODER_L2_HELLO_OK, compile it with gcc to produce ./hello, run it, and \
                      report the output.";

/// Owns a freshly created `/tmp/qoder-l2-<pid>-<seq>` workdir and removes it on drop.
pub(crate) struct WorkdirGuard(PathBuf);

impl WorkdirGuard {
    pub(crate) fn create(override_root: Option<PathBuf>) -> Result<Self, String> {
        let root = match override_root {
            Some(root) => {
                let abs = if root.is_absolute() {
                    root
                } else {
                    std::env::current_dir()
                        .map_err(|e| format!("current_dir: {e}"))?
                        .join(root)
                };
                fs::create_dir(&abs)
                    .map_err(|e| format!("create workdir {}: {e}", abs.display()))?;
                abs
            }
            None => Self::create_unique()?,
        };
        let guard = Self(root);
        for sub in ["home", "work"] {
            let p = guard.0.join(sub);
            fs::create_dir(&p).map_err(|e| format!("create {}: {e}", p.display()))?;
        }
        Ok(guard)
    }

    fn create_unique() -> Result<PathBuf, String> {
        let parent = Path::new("/tmp");
        let pid = std::process::id();
        for seq in 0..100u32 {
            let candidate = parent.join(format!("qoder-l2-{pid}-{seq}"));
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

    fn root(&self) -> &Path {
        &self.0
    }

    pub(crate) fn home_dir(&self) -> PathBuf {
        self.0.join("home")
    }

    pub(crate) fn work_dir(&self) -> PathBuf {
        self.0.join("work")
    }
}

impl Drop for WorkdirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs the Level 2 scenario and returns verified mock protocol counters.
pub fn run_l2_checked(
    workdir_override: Option<PathBuf>,
    qoder_bin: &str,
) -> Result<MockStats, String> {
    let guard = WorkdirGuard::create(workdir_override)?;
    println!("L2 workdir: {}", guard.root().display());
    let work_dir = guard.work_dir();
    let server = MockServer::start(PERSONAL_TOKEN, work_dir.clone())?;
    let port = server.port();
    let base = format!("http://127.0.0.1:{port}");

    let mut cmd = mock_command(&guard, qoder_bin, &base, "dumb");
    cmd.args([
        "--model",
        MODEL_KEY,
        "--yolo",
        "--no-session-persistence",
        "-p",
        PROMPT,
    ]);

    let output = cmd
        .output()
        .map_err(|e| format!("launch {qoder_bin}: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let stats_res = server.shutdown();
    let stats = match stats_res {
        Ok(stats) => stats,
        Err(err) => return Err(format!("mock server shutdown: {err}")),
    };

    if !output.status.success() {
        return Err(format!(
            "qodercli exited {}\nstdout:\n{stdout}\nstderr:\n{stderr}\nmock={stats:?}",
            output.status
        ));
    }
    if !stdout.contains(EXPECTED_TASK_DONE) {
        return Err(format!(
            "stdout missing '{EXPECTED_TASK_DONE}':\n{stdout}\nstderr:\n{stderr}\nmock={stats:?}"
        ));
    }
    if let Err(err) = verify_disk_artifacts(&work_dir) {
        return Err(format!(
            "{err}\nstdout:\n{stdout}\nstderr:\n{stderr}\nmock={stats:?}"
        ));
    }
    if !stats.errors.is_empty() {
        return Err(format!("mock protocol errors: {:?}", stats.errors));
    }
    if stats.token_exchange_requests != 1
        || stats.userinfo_requests != 1
        || stats.model_list_requests == 0
        || stats.inference_requests != 3
        || !stats.write_result_verified
        || !stats.bash_result_verified
    {
        return Err(format!(
            "L2 MockStats mismatch: {stats:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    Ok(stats)
}

pub(crate) fn mock_command(
    guard: &WorkdirGuard,
    qoder_bin: &str,
    base: &str,
    term: &str,
) -> Command {
    let mut cmd = Command::new(qoder_bin);
    cmd.current_dir(guard.work_dir());
    cmd.env_clear();
    cmd.env("HOME", guard.home_dir());
    cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin:/sbin");
    cmd.env("SHELL", "/bin/sh");
    cmd.env("TERM", term);
    cmd.env("LC_ALL", "C");
    cmd.env("QODER_CONFIG_DIR", guard.home_dir().join(".qoder"));
    cmd.env("QODER_PERSONAL_ACCESS_TOKEN", PERSONAL_TOKEN);
    cmd.env("QODER_CONFIG_SERVICE_URL", &base);
    cmd.env("NO_PROXY", "127.0.0.1,localhost");
    cmd.env("no_proxy", "127.0.0.1,localhost");
    let endpoint_map = format!(
        "center={base},inference={base},fastinference={base},securityinference={base},\
         openapi={base},websearch={base},base={base}"
    );
    cmd.env("QODER_ENDPOINT_MAP", endpoint_map);
    cmd
}

fn verify_disk_artifacts(work_dir: &Path) -> Result<(), String> {
    let hello_c = work_dir.join("hello.c");
    let hello_bin = work_dir.join("hello");
    let written =
        fs::read_to_string(&hello_c).map_err(|e| format!("read {}: {e}", hello_c.display()))?;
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
    let out = Command::new(&hello_bin)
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
    let expected = format!("{EXPECTED_HELLO_OK}\n");
    if bin_stdout != expected {
        return Err(format!(
            "binary output mismatch: expected {expected:?}, got {bin_stdout:?}"
        ));
    }
    Ok(())
}
