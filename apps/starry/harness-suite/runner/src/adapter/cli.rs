//! Generic CLI adapter driver.
//!
//! An adapter manifest is data: a launch command with placeholders, optional
//! environment, and optional config templates. This module materialises the
//! isolated workdir/home, writes config files, spawns the harness in its own
//! process group, and gives the engine a bounded wait with tree cleanup.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::adapter::manifest::AgentManifest;

/// Fixed API key the offline mock accepts. Deliberately not a secret.
pub const MOCK_API_KEY: &str = "harness-suite-mock-key";

/// How often `wait_timeout` polls `try_wait`.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[cfg(unix)]
const SIGKILL: i32 = 9;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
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
    pub fn prepare(&self) -> Result<(), String> {
        create_dir(&self.workdir, "workdir")?;
        create_dir(&self.home, "home")?;

        for config in &self.manifest.config_files {
            let template_path = self.adapter_dir.join(&config.template);
            let template = fs::read_to_string(&template_path).map_err(|err| {
                format!("read config template {}: {err}", template_path.display())
            })?;

            let destination = PathBuf::from(self.substitute(&config.path, ""));
            if let Some(parent) = destination.parent() {
                if !parent.as_os_str().is_empty() {
                    create_dir(parent, "config directory")?;
                }
            }
            fs::write(&destination, self.substitute(&template, ""))
                .map_err(|err| format!("write config {}: {err}", destination.display()))?;
        }
        Ok(())
    }

    /// Spawn the harness for `prompt` with the workdir as cwd and `HOME` set to
    /// the isolated home. Stdout/stderr are drained by reader threads.
    pub fn launch(&self, prompt: &str) -> Result<AgentProcess, String> {
        let argv: Vec<String> = self
            .manifest
            .launch
            .cmd
            .iter()
            .map(|argument| self.substitute(argument, prompt))
            .collect();
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| format!("adapter `{}` has an empty launch command", self.manifest.id))?;

        let mut command = Command::new(program);
        command
            .args(arguments)
            .current_dir(&self.workdir)
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &self.manifest.launch.env {
            command.env(key, self.substitute(value, prompt));
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group so kill_tree can reap grandchildren.
            command.process_group(0);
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

        Ok(AgentProcess {
            child,
            stdout_thread: Some(spawn_reader(stdout)),
            stderr_thread: Some(spawn_reader(stderr)),
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    /// Replace manifest placeholders in one string.
    fn substitute(&self, text: &str, prompt: &str) -> String {
        text.replace("{prompt}", prompt)
            .replace("{mock_url}", &self.mock_url)
            .replace("{mock_key}", MOCK_API_KEY)
            .replace("{suite_bin_dir}", &self.suite_bin_dir.to_string_lossy())
            .replace("{workdir}", &self.workdir.to_string_lossy())
            .replace("{home}", &self.home.to_string_lossy())
    }
}

fn create_dir(path: &Path, what: &str) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|err| format!("create {what} {}: {err}", path.display()))
}

fn spawn_reader(mut stream: impl Read + Send + 'static) -> JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// A spawned harness process with captured output.
pub struct AgentProcess {
    child: Child,
    stdout_thread: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    stderr_thread: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    /// Captured stdout; filled in by [`AgentProcess::wait_timeout`] or
    /// [`AgentProcess::kill_tree`].
    pub stdout: String,
    /// Captured stderr; filled in by [`AgentProcess::wait_timeout`] or
    /// [`AgentProcess::kill_tree`].
    pub stderr: String,
}

impl AgentProcess {
    /// Wait up to `timeout`, polling every 20 ms. On timeout the whole process
    /// group is killed, output is drained, and an error is returned.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Ok(self.finish(status)),
                Ok(None) => {}
                Err(err) => return Err(format!("wait for agent: {err}")),
            }
            if Instant::now() >= deadline {
                let _ = self.kill_tree();
                return Err(format!("agent did not exit within {timeout:?}"));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Kill the process group (falling back to the direct child) and collect
    /// the exit status and remaining output.
    pub fn kill_tree(&mut self) -> Result<ExitStatus, String> {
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
        Ok(self.finish(status))
    }

    /// Join the reader threads and publish their output.
    fn finish(&mut self, status: ExitStatus) -> ExitStatus {
        self.stdout = join_reader(self.stdout_thread.take());
        self.stderr = join_reader(self.stderr_thread.take());
        status
    }
}

fn join_reader(handle: Option<JoinHandle<std::io::Result<Vec<u8>>>>) -> String {
    match handle.map(JoinHandle::join) {
        None => String::new(),
        Some(Ok(Ok(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        Some(Ok(Err(err))) => format!("<failed to read output: {err}>"),
        Some(Err(_)) => "<output reader thread panicked>".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::{adapter::manifest::AgentManifest, mock::json::Json};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn prepare_materialises_config_templates_with_placeholders() {
        let root = std::env::temp_dir().join(format!(
            "harness-suite-cli-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let adapter_dir = root.join("adapter");
        fs::create_dir_all(&adapter_dir).expect("create adapter dir");
        fs::write(
            adapter_dir.join("config.tmpl"),
            "url={mock_url}\nkey={mock_key}\nhome={home}\nwork={workdir}\nbin={suite_bin_dir}\n",
        )
        .expect("write template");

        let manifest = AgentManifest::parse(
            &Json::parse(
                r#"{
                    "id": "test",
                    "protocol": "anthropic",
                    "config_files": [
                        {"path": "{home}/nested/config.json", "template": "config.tmpl"}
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
        let contents =
            fs::read_to_string(home.join("nested/config.json")).expect("config was written");
        assert_eq!(
            contents,
            format!(
                "url=http://127.0.0.1:1\nkey={MOCK_API_KEY}\nhome={}\nwork={}\nbin={}\n",
                home.display(),
                workdir.display(),
                suite_bin_dir.display()
            )
        );

        let _ = fs::remove_dir_all(&root);
    }
}
