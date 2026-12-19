//! Ownership-safe temporary workdir guard and shared offline Claude CLI helpers.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
};

/// Owns a freshly created workdir (`home/` and `work/` subdirectories) and removes
/// only that directory on drop. Pre-existing target paths are rejected atomically.
pub struct WorkdirGuard(PathBuf);

impl WorkdirGuard {
    /// Creates a new workdir at `override_root` (refusing any pre-existing path) or
    /// allocates a unique directory `<prefix>-<pid>-<seq>` under `/var/tmp`.
    pub fn create(override_root: Option<PathBuf>, default_prefix: &str) -> Result<Self, String> {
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
                    if e.kind() == ErrorKind::AlreadyExists {
                        format!("refusing to use existing workdir {}", abs.display())
                    } else {
                        format!("create {}: {e}", abs.display())
                    }
                })?;
                abs
            }
            None => Self::create_unique_in(Path::new("/var/tmp"), default_prefix)?,
        };
        let guard = Self(abs);
        for sub in ["home", "work"] {
            let p = guard.0.join(sub);
            fs::create_dir(&p).map_err(|e| format!("create {}: {e}", p.display()))?;
        }
        Ok(guard)
    }

    pub fn root(&self) -> &Path {
        &self.0
    }

    pub fn home_dir(&self) -> PathBuf {
        self.0.join("home")
    }

    pub fn work_dir(&self) -> PathBuf {
        self.0.join("work")
    }

    fn create_unique_in(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent {}: {e}", parent.display()))?;
        let pid = std::process::id();
        for seq in 0..64u32 {
            let candidate = parent.join(format!("{prefix}-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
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

/// Builds a `Command` for `claude_bin` with isolated `HOME`, proxy variables scrubbed,
/// and offline auto-update/telemetry disabled against loopback `base_url`.
pub fn configure_offline_claude_cmd(
    claude_bin: &str,
    home_dir: &Path,
    work_dir: &Path,
    base_url: &str,
    api_key: &str,
) -> Command {
    let path_env =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin:/sbin".into());
    let mut cmd = Command::new(claude_bin);
    cmd.current_dir(work_dir);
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
    cmd.env("HOME", home_dir).envs([
        ("PATH", path_env.as_str()),
        ("SHELL", "/bin/bash"),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
        ("ANTHROPIC_BASE_URL", base_url),
        ("ANTHROPIC_API_KEY", api_key),
        ("DISABLE_AUTOUPDATER", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_ERROR_REPORTING", "1"),
        ("IS_SANDBOX", "1"),
    ]);
    cmd
}

/// Single-quotes a filesystem path for POSIX shell commands.
pub fn shell_quote(path: &Path) -> String {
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
            std::env::temp_dir().join(format!("claude-workdir-existing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create temp test dir");
        let sentinel = base.join("keep.txt");
        fs::write(&sentinel, b"do-not-delete").expect("write sentinel");

        let err = WorkdirGuard::create(Some(base.clone()), "claude-test")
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
            std::env::temp_dir().join(format!("claude-workdir-new-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(&parent).expect("create parent");
        let sibling = parent.join("sibling.txt");
        fs::write(&sibling, b"untouched").expect("write sibling");

        let target = parent.join("run-dir");
        {
            let guard = WorkdirGuard::create(Some(target.clone()), "claude-test")
                .expect("create fresh workdir");
            assert!(guard.home_dir().is_dir());
            assert!(guard.work_dir().is_dir());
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
            std::env::temp_dir().join(format!("claude-workdir-unique-{}", std::process::id()));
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
