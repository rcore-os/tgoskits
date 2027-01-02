use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(unix)]
use anyhow::bail;
use anyhow::{Context, ensure};

use crate::support::process::find_host_binary_candidates;

const HOST_PREBUILD_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

pub(super) struct HostPrebuild {
    script: PathBuf,
    bash: PathBuf,
    #[cfg(unix)]
    kill: PathBuf,
}

impl HostPrebuild {
    pub(super) fn check(script: &Path) -> anyhow::Result<Self> {
        ensure!(
            script.is_file(),
            "missing Starry host script {}",
            script.display()
        );
        Ok(Self {
            script: script.to_path_buf(),
            bash: find_host_binary_candidates(&["bash"])?.canonicalize()?,
            #[cfg(unix)]
            kill: find_host_binary_candidates(&["kill"])?.canonicalize()?,
        })
    }

    pub(super) async fn run(
        &self,
        working_directory: &Path,
        environment: &[(&str, &Path)],
        variables: &[(&str, &str)],
    ) -> anyhow::Result<()> {
        let mut command = tokio::process::Command::new(&self.bash);
        command
            .arg(&self.script)
            .current_dir(working_directory)
            .envs(environment.iter().copied())
            .envs(variables.iter().copied())
            .env_remove("BASH_ENV");
        #[cfg(unix)]
        {
            command.process_group(0);
            command
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let mut child = command
                .spawn()
                .with_context(|| format!("failed to spawn {}", self.script.display()))?;
            let pid = child
                .id()
                .context("Starry host prebuild has no process ID")?;
            let mut group = ProcessGroup {
                kill: &self.kill,
                pid: Some(pid),
            };
            let outcome = tokio::time::timeout(HOST_PREBUILD_TIMEOUT, child.wait()).await;
            group.stop()?;
            let status = match outcome {
                Ok(status) => status?,
                Err(_) => {
                    child
                        .wait()
                        .await
                        .context("reaping timed-out Starry host prebuild")?;
                    bail!("Starry host prebuild {} timed out", self.script.display());
                }
            };
            ensure!(
                status.success(),
                "{} exited with status {status}",
                self.script.display()
            );
            Ok(())
        }
        #[cfg(not(unix))]
        {
            crate::support::process::run_process(
                &mut command,
                HOST_PREBUILD_TIMEOUT.as_secs(),
                &format!("Starry host prebuild {}", self.script.display()),
            )
            .await
        }
    }
}

// On cancellation, terminate the script's process group before its caller
// removes the run directory. The preparation contract does not allow daemons.
#[cfg(unix)]
struct ProcessGroup<'a> {
    kill: &'a Path,
    pid: Option<u32>,
}

#[cfg(unix)]
impl Drop for ProcessGroup<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("failed to stop Starry host prebuild process group: {error}");
        }
    }
}

#[cfg(unix)]
impl ProcessGroup<'_> {
    fn stop(&mut self) -> anyhow::Result<()> {
        let Some(pid) = self.pid.take() else {
            return Ok(());
        };
        let group = format!("-{pid}");
        let result = std::process::Command::new(self.kill)
            .args(["-KILL", "--", &group])
            .output()
            .context("failed to signal Starry host prebuild process group")?;
        if !result.status.success() {
            // A foreground script normally leaves no process group behind.
            let still_running = std::process::Command::new(self.kill)
                .args(["-0", "--", &group])
                .output()
                .context("failed to inspect Starry host prebuild process group")?;
            ensure!(
                !still_running.status.success(),
                "failed to stop Starry host prebuild process group {pid}: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
        }
        Ok(())
    }
}
