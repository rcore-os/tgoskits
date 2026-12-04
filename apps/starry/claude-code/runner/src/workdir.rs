//! Ownership-safe temporary workdir guard shared by Level 2 and Level 3 scenarios.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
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

#[cfg(test)]
mod tests {
    use super::*;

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
